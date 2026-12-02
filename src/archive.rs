//! Catalog archives (design "Import" and "Export"): reading a `.tar.gz` or a
//! directory into stored files with the import rules, and writing a
//! `.tar.gz`. Pure: no database.
//!
//! Import rules for a tarball: only regular files become documents; the pax
//! global header `git archive` writes and directory entries are skipped; any
//! other entry type (symlink, hardlink, device, FIFO), a path that is not
//! UTF-8, holds a control character (NUL, which Postgres `text` cannot store,
//! newline, ...), is absolute, has a `..` component or is not in normal form,
//! a duplicate path, and a file that is also another file's directory (`a`
//! beside `a/b.md`) each refuse the whole import, and every problem is
//! listed. The uncompressed total is capped.
//!
//! A directory follows different rules, on purpose (design "Import", step 1):
//! it is read through M1's listing contract ([`DiskWorkspace`]'s
//! `list_files`), so it is never refused for its entries. A symlink that
//! resolves inside the catalog to a regular file is imported as that file's
//! bytes (a link is flattened); a dangling or outside symlink, a special file
//! (FIFO, socket, device) and a non-UTF-8 name (with everything below it) are
//! skipped with a `tracing` warning, not listed as problems. So
//! `import --replace` from a directory holding such entries drops or flattens
//! them where the same tree as a tarball would be refused. Only the size cap
//! refuses a directory import.

use std::collections::btree_map::Entry as MapEntry;
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, Read, Seek, Write};
use std::path::Path;

use chrono::{DateTime, Utc};
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use flate2::Compression;
use tar::{Archive, Builder, EntryType, Header};

use crate::attachments::manifest::TOMBSTONE_SUFFIX;
use crate::error::OkfError;
use crate::okf::paths::{basename, in_files_tree};
use crate::okf::workspace::{files_that_are_directories, DiskWorkspace, StoredFile, Workspace};

/// A catalog's files: catalog-relative path to file, sorted by path.
pub type Files = BTreeMap<String, StoredFile>;

/// Literal files, as an import takes them (test support, for the store and
/// tool tests).
///
/// # Arguments
/// * `entries` - `(path, text)` pairs.
///
/// # Returns
/// The files, none executable.
#[cfg(test)]
pub(crate) fn files(entries: &[(&str, &str)]) -> Files {
    entries
        .iter()
        .map(|(path, text)| {
            let file = StoredFile {
                content: text.as_bytes().to_vec(),
                executable: false,
            };
            (path.to_string(), file)
        })
        .collect()
}

/// What an exported file holds.
// Not `Copy` or `Clone`: a reader is consumed once, by the tarball writer.
pub enum ExportContent<'a> {
    /// Bytes already in memory.
    Bytes(&'a [u8]),
    /// Bytes read as they are written, so a large file is never held whole
    /// (an attachment's blob). The tar header names `size` before the first
    /// byte is read, so a reader that ends early, or holds more, fails the
    /// export instead of writing a corrupt archive.
    Reader {
        /// The exact length the reader must yield.
        size: u64,
        /// Where the bytes come from; read on the writing (blocking) thread.
        // `dyn Read + Send`: any reader that can move to that thread.
        read: Box<dyn Read + Send + 'a>,
    },
}

impl ExportContent<'_> {
    /// The number of bytes the file holds.
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(uninstrumented_fn, reason = "one-line accessor")
    )]
    pub fn len(&self) -> u64 {
        match self {
            Self::Bytes(bytes) => bytes.len() as u64,
            Self::Reader { size, .. } => *size,
        }
    }

    /// Whether the file is empty.
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(uninstrumented_fn, reason = "one-line accessor")
    )]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

// `From<&[u8]>`: lets `content: bytes.into()` read like the plain field it was.
impl<'a> From<&'a [u8]> for ExportContent<'a> {
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(uninstrumented_fn, reason = "one-line conversion")
    )]
    fn from(bytes: &'a [u8]) -> Self {
        Self::Bytes(bytes)
    }
}

impl std::fmt::Debug for ExportContent<'_> {
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(uninstrumented_fn, reason = "Debug glue")
    )]
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Bytes(bytes) => write!(formatter, "Bytes({} bytes)", bytes.len()),
            Self::Reader { size, .. } => write!(formatter, "Reader({size} bytes)"),
        }
    }
}

/// One file to export.
#[derive(Debug)]
pub struct ExportFile<'a> {
    /// Catalog-relative path.
    pub path: &'a str,
    /// The exact bytes.
    pub content: ExportContent<'a>,
    /// Written with mode 0755 when set, else 0644.
    pub executable: bool,
    /// The entry's modification time.
    pub modified: DateTime<Utc>,
}

/// An attachment entry of an imported archive, copied to an unnamed
/// temporary file as it was read.
#[derive(Debug)]
pub struct SpooledFile {
    /// The bytes, rewound to the start. Unlinked at creation: it vanishes when
    /// dropped, and with the process if it crashes.
    pub file: File,
    /// The entry's length in bytes.
    pub len: u64,
    /// Whether the entry's tar mode had an execute bit, kept so an archive read
    /// without attachment handling gives back what [`read_tarball`] would.
    pub executable: bool,
}

/// An archive read with attachment entries spooled to disk.
#[derive(Debug, Default)]
pub struct SpooledArchive {
    /// Every other file, in memory: concept documents and tombstones among them.
    pub files: Files,
    /// Each file under a `.files/` folder that is not a `.purged.json`
    /// tombstone, by path.
    pub attachments: BTreeMap<String, SpooledFile>,
}

impl SpooledArchive {
    /// Reads the spooled entries back into memory, as an archive read
    /// without spooling holds them. For a catalog that treats `.files/` paths
    /// as ordinary files (it is not ready for attachments), where today's
    /// rules apply to every path.
    ///
    /// # Returns
    /// Every file.
    ///
    /// # Errors
    /// [`OkfError::Io`] if a spooled file cannot be read.
    #[tracing::instrument(level = "debug", skip_all)]
    pub fn into_files(self) -> Result<Files, OkfError> {
        let Self {
            mut files,
            attachments,
        } = self;
        for (path, mut spooled) in attachments {
            let mut content = Vec::with_capacity(usize::try_from(spooled.len).unwrap_or(0));
            spooled
                .file
                .read_to_end(&mut content)
                .map_err(|source| OkfError::Io {
                    path: path.clone(),
                    source,
                })?;
            files.insert(
                path,
                StoredFile {
                    content,
                    executable: spooled.executable,
                },
            );
        }
        Ok(files)
    }
}

/// Reads a `.tar.gz` for import.
///
/// # Arguments
/// * `input` - the gzip-compressed tar stream (`impl Read`: a file, stdin, a
///   byte slice).
/// * `max_bytes` - the largest uncompressed stream allowed (`max_import_bytes`).
///
/// # Returns
/// Every regular file, by path.
///
/// # Errors
/// [`OkfError::ImportRefused`] listing every rule violation, or saying the
/// input is not a readable `.tar.gz` or expands past `max_bytes`.
#[tracing::instrument(level = "debug", skip_all)]
pub fn read_tarball(input: impl Read, max_bytes: u64) -> Result<Files, OkfError> {
    read_capped_archive(input, max_bytes, None).map(|archive| archive.files)
}

/// [`read_tarball`] with attachment entries spooled to disk instead of held in
/// memory (plan Task 13, decision P4).
///
/// An entry is an attachment when a folder in its path ends in `.files` and
/// its name does not end in `.purged.json` (a tombstone is a few bytes of
/// JSON and stays in memory with the concept documents). Each is copied into
/// an unnamed temporary file in `spool_dir`. The cap still counts the whole
/// uncompressed stream.
///
/// # Arguments
/// * `input` - the gzip-compressed tar stream.
/// * `max_bytes` - the largest uncompressed stream allowed (`max_import_bytes`).
/// * `spool_dir` - where the temporary files go.
///
/// # Returns
/// The in-memory files and the spooled attachments.
///
/// # Errors
/// As [`read_tarball`]; [`OkfError::Io`] if a temporary file cannot be
/// created or written (a full disk, say).
#[tracing::instrument(level = "debug", skip_all)]
pub fn read_tarball_spooled(
    input: impl Read,
    max_bytes: u64,
    spool_dir: &Path,
) -> Result<SpooledArchive, OkfError> {
    read_capped_archive(input, max_bytes, Some(spool_dir))
}

/// Reads the archive under the cap; `spool` turns attachment spooling on.
#[tracing::instrument(level = "trace", skip_all)]
fn read_capped_archive(
    input: impl Read,
    max_bytes: u64,
    spool: Option<&Path>,
) -> Result<SpooledArchive, OkfError> {
    let mut archive = Archive::new(Capped {
        inner: GzDecoder::new(input),
        remaining: max_bytes,
        exceeded: false,
    });
    let result = read_entries(&mut archive, spool);
    // Check the cap first: once it trips, every later read fails, and the
    // read error says less than this does.
    if archive.into_inner().exceeded {
        return Err(too_large(max_bytes));
    }
    result
}

/// Is this entry an attachment to spool: under a `.files/` folder, and not a
/// tombstone?
#[cfg_attr(
    dylint_lib = "hyp_tracing",
    allow(uninstrumented_fn, reason = "pure predicate")
)]
fn is_spooled_path(path: &str) -> bool {
    in_files_tree(path) && !path.ends_with(TOMBSTONE_SUFFIX)
}

/// Copies one entry to an unnamed temporary file in `dir`, rewound.
#[tracing::instrument(level = "trace", skip_all)]
fn spool_entry(
    entry: &mut impl Read,
    dir: &Path,
    path: &str,
    executable: bool,
) -> Result<SpooledFile, OkfError> {
    let io_error = |source| OkfError::Io {
        path: path.to_string(),
        source,
    };
    let mut file = tempfile::tempfile_in(dir).map_err(io_error)?;
    // A read failure here is the archive's (a corrupt stream or the cap); a
    // write failure is the disk's. `io::copy` cannot tell them apart, so a
    // failed copy is reported as an unreadable archive, and a full disk shows
    // in the message.
    let len = io::copy(entry, &mut file).map_err(not_an_archive)?;
    file.rewind().map_err(io_error)?;
    Ok(SpooledFile {
        file,
        len,
        executable,
    })
}

/// Reads every entry, collecting rule violations instead of stopping at the first.
#[tracing::instrument(level = "trace", skip_all)]
fn read_entries<R: Read>(
    archive: &mut Archive<R>,
    spool: Option<&Path>,
) -> Result<SpooledArchive, OkfError> {
    let mut files = Files::new();
    let mut attachments = BTreeMap::new();
    let mut problems = Vec::new();
    for entry in archive.entries().map_err(not_an_archive)? {
        let mut entry = entry.map_err(not_an_archive)?;
        match entry.header().entry_type() {
            // `git archive`'s pax global header (it holds the commit id) and
            // directory entries carry no file.
            EntryType::XGlobalHeader | EntryType::Directory => continue,
            EntryType::Regular => {}
            other => {
                problems.push(format!(
                    "{}: {other:?} entries are not allowed",
                    shown(&entry.path_bytes())
                ));
                continue;
            }
        }
        // `path_bytes` borrows the entry; `checked_path` copies the name out
        // into an owned `String`, so the borrow ends before `read_to_end`
        // needs the entry mutably.
        let path = match checked_path(&entry.path_bytes()) {
            Ok(path) => path,
            Err(problem) => {
                problems.push(problem);
                continue;
            }
        };
        if let Some(dir) = spool.filter(|_| is_spooled_path(&path)) {
            let mode = entry.header().mode().map_err(not_an_archive)?;
            let spooled = spool_entry(&mut entry, dir, &path, mode & 0o111 != 0)?;
            // A path seen twice is refused, as for any other file.
            match attachments.entry(path) {
                MapEntry::Vacant(slot) => {
                    slot.insert(spooled);
                }
                MapEntry::Occupied(slot) => {
                    problems.push(format!("{}: appears more than once", slot.key()));
                }
            }
            continue;
        }
        let mode = entry.header().mode().map_err(not_an_archive)?;
        // `size` is the header's claim; it only sizes the buffer, and the cap
        // still bounds what is read.
        let capacity = usize::try_from(entry.size()).map_or(0, |size| size.min(1 << 20));
        let mut content = Vec::with_capacity(capacity);
        entry.read_to_end(&mut content).map_err(not_an_archive)?;
        let file = StoredFile {
            content,
            executable: mode & 0o111 != 0,
        };
        // `entry` API, Python's `setdefault`: one map lookup either way.
        match files.entry(path) {
            MapEntry::Vacant(slot) => {
                slot.insert(file);
            }
            MapEntry::Occupied(slot) => {
                problems.push(format!("{}: appears more than once", slot.key()));
            }
        }
    }
    problems.extend(
        files_that_are_directories(&files)
            .map(|path| format!("{path}: is a file and also the directory of another file")),
    );
    problems.extend(spooled_that_clash(&files, &attachments));
    if problems.is_empty() {
        Ok(SpooledArchive { files, attachments })
    } else {
        Err(OkfError::ImportRefused { problems })
    }
}

/// The problem lines for a spooled attachment whose folder (any ancestor of
/// its path) is also a file, in memory or spooled.
#[tracing::instrument(level = "trace", skip_all)]
fn spooled_that_clash(files: &Files, attachments: &BTreeMap<String, SpooledFile>) -> Vec<String> {
    let mut clashes = std::collections::BTreeSet::new();
    for path in attachments.keys() {
        // Every proper prefix ending before a `/` names a folder of `path`.
        for (index, _) in path.match_indices('/') {
            let folder = &path[..index];
            if files.contains_key(folder) || attachments.contains_key(folder) {
                clashes.insert(folder.to_string());
            }
        }
    }
    clashes
        .into_iter()
        .map(|path| format!("{path}: is a file and also the directory of another file"))
        .collect()
}

/// A raw entry name for a message: lossy UTF-8 (bad bytes become U+FFFD),
/// with control characters escaped (`\0`, `\n`) so one problem stays one line.
#[cfg_attr(
    dylint_lib = "hyp_tracing",
    allow(
        uninstrumented_fn,
        reason = "trivial accessor or conversion: returns or maps a value, a span would record nothing new"
    )
)]
fn shown(raw: &[u8]) -> String {
    // `escape_debug` is lazy (an iterator of chars); `to_string` collects it.
    String::from_utf8_lossy(raw).escape_debug().to_string()
}

/// A tar entry name as a catalog path, or the problem line saying why it
/// can't be one.
#[tracing::instrument(level = "trace", skip_all)]
fn checked_path(raw: &[u8]) -> Result<String, String> {
    let reason = match std::str::from_utf8(raw) {
        Err(_) => "the name is not UTF-8",
        Ok("") => "the name is empty",
        // `char::is_control` as a predicate: Python's `any(c.iscntrl() ...)`.
        Ok(path) if path.contains(char::is_control) => "the name contains a control character",
        Ok(path) if path.starts_with('/') => "absolute paths are not allowed",
        Ok(path) if path.split('/').any(|part| part == "..") => "'..' components are not allowed",
        Ok(path) if path.split('/').any(|part| part.is_empty() || part == ".") => {
            "the path is not in normal form ('./', '//' or a trailing '/')"
        }
        Ok(path) => return Ok(path.to_string()),
    };
    Err(format!("{}: {reason}", shown(raw)))
}

/// Reads a catalog directory for import: every file M1's listing contract
/// returns (symlinks only inside the catalog), except `.git` (a directory or
/// a worktree's link file), `.worktrees/` and `__pycache__/`. Dotfiles are kept.
/// Unlike [`read_tarball`], entries the listing skips are not refused (see
/// the module documentation).
///
/// # Arguments
/// * `root` - the catalog directory (a checkout, say).
/// * `max_bytes` - the largest total content allowed (`max_import_bytes`).
///
/// # Returns
/// Every file, by path.
///
/// # Errors
/// [`OkfError::Io`] if the directory or a file can't be read;
/// [`OkfError::ImportRefused`] past `max_bytes`.
#[tracing::instrument(level = "debug", skip_all)]
pub fn read_directory(root: &Path, max_bytes: u64) -> Result<Files, OkfError> {
    read_directory_with(root, max_bytes, None).map(|archive| archive.files)
}

/// [`read_directory`] with attachment files (those under a `.files/` folder,
/// other than tombstones) copied to unnamed temporary files in `spool_dir`
/// instead of held in memory, as [`read_tarball_spooled`] does for a tarball.
///
/// # Arguments
/// * `root` - the catalog directory.
/// * `max_bytes` - the largest total content allowed.
/// * `spool_dir` - where attachment files are copied.
///
/// # Errors
/// As [`read_directory`]; [`OkfError::Io`] if a temporary file fails.
#[tracing::instrument(level = "debug", skip_all)]
pub fn read_directory_spooled(
    root: &Path,
    max_bytes: u64,
    spool_dir: &Path,
) -> Result<SpooledArchive, OkfError> {
    read_directory_with(root, max_bytes, Some(spool_dir))
}

/// The directory walk behind [`read_directory`] and [`read_directory_spooled`].
#[tracing::instrument(level = "trace", skip_all)]
fn read_directory_with(
    root: &Path,
    max_bytes: u64,
    spool: Option<&Path>,
) -> Result<SpooledArchive, OkfError> {
    let workspace = DiskWorkspace::new(root)?;
    let mut files = Files::new();
    let mut attachments = BTreeMap::new();
    let mut remaining = max_bytes;
    // `list_files` already prunes `.git` and `.worktrees` directories (at any
    // depth); a `.git` *file* and `__pycache__` are dropped here.
    for path in workspace.list_files()? {
        if basename(&path) == ".git" || path.split('/').any(|part| part == "__pycache__") {
            continue;
        }
        let io_error = |source| OkfError::Io {
            path: path.clone(),
            source,
        };
        let full = workspace.root().join(&path);
        if let Some(dir) = spool.filter(|_| is_spooled_path(&path)) {
            let file = File::open(&full).map_err(io_error)?;
            let executable = is_executable(&file.metadata().map_err(io_error)?);
            // One byte past `remaining` is enough to know the cap is crossed.
            let spooled = spool_entry(
                &mut file.take(remaining.saturating_add(1)),
                dir,
                &path,
                executable,
            )?;
            if spooled.len > remaining {
                return Err(too_large(max_bytes));
            }
            remaining -= spooled.len;
            attachments.insert(path, spooled);
            continue;
        }
        let file = read_capped(&full, remaining)
            .map_err(io_error)?
            .ok_or_else(|| too_large(max_bytes))?;
        // `read_capped` read at most `remaining` bytes, so this cannot underflow.
        remaining -= file.content.len() as u64;
        files.insert(path, file);
    }
    Ok(SpooledArchive { files, attachments })
}

/// Reads one file, holding at most `limit` bytes of it in memory.
///
/// # Returns
/// The file; `None` if it is longer than `limit`.
#[tracing::instrument(level = "trace", skip_all)]
fn read_capped(path: &Path, limit: u64) -> io::Result<Option<StoredFile>> {
    let file = File::open(path)?;
    // The mode comes from the open handle, so it describes the file read.
    let executable = is_executable(&file.metadata()?);
    let mut content = Vec::new();
    // `take(limit + 1)` stops reading one byte past the limit: enough to know
    // the file is too long without reading the rest of it.
    file.take(limit.saturating_add(1))
        .read_to_end(&mut content)?;
    if content.len() as u64 > limit {
        return Ok(None);
    }
    Ok(Some(StoredFile {
        content,
        executable,
    }))
}

/// Does the file have any execute bit set?
#[cfg(unix)]
#[tracing::instrument(level = "trace", skip_all)]
fn is_executable(metadata: &std::fs::Metadata) -> bool {
    // `PermissionsExt` is the Unix-only extension that exposes the mode bits.
    use std::os::unix::fs::PermissionsExt;
    metadata.permissions().mode() & 0o111 != 0
}

/// Elsewhere there are no execute bits.
#[cfg(not(unix))]
fn is_executable(_metadata: &std::fs::Metadata) -> bool {
    false
}

/// Writes a `.tar.gz` of `files`, in the order given, with no top-level
/// directory, modes 0644/0755 and each file's modification time.
///
/// A [`ExportContent::Reader`] is read as it is written, one file at a time,
/// and must yield exactly its `size` bytes.
///
/// # Arguments
/// * `out` - where to write (`impl Write`: a file, stdout, a `Vec<u8>`).
/// * `files` - the files (anything that yields them, a `Vec` or an iterator
///   that opens each reader lazily).
///
/// # Returns
/// `out`, after the gzip stream is finished.
///
/// # Errors
/// [`OkfError::Io`] if writing fails, or a reader ends early or holds more
/// than its `size`.
#[tracing::instrument(level = "debug", skip_all)]
pub fn write_tarball<'a, W: Write>(
    out: W,
    files: impl IntoIterator<Item = ExportFile<'a>>,
) -> Result<W, OkfError> {
    let mut builder = Builder::new(GzEncoder::new(out, Compression::default()));
    for file in files {
        let mut header = Header::new_ustar();
        header.set_entry_type(EntryType::Regular);
        header.set_size(file.content.len());
        header.set_mode(if file.executable { 0o755 } else { 0o644 });
        // Before 1970 cannot happen for a server-written time; 0 is a safe floor.
        header.set_mtime(u64::try_from(file.modified.timestamp()).unwrap_or(0));
        // `append_data` sets the path (adding a GNU long-name entry for a long
        // one) and the header checksum.
        let appended = match file.content {
            ExportContent::Bytes(bytes) => builder.append_data(&mut header, file.path, bytes),
            ExportContent::Reader { size, read } => {
                builder.append_data(&mut header, file.path, Exact::new(read, size))
            }
        };
        appended.map_err(|source| export_error(file.path, source))?;
    }
    let encoder = builder
        .into_inner()
        .map_err(|source| export_error("<archive>", source))?;
    encoder
        .finish()
        .map_err(|source| export_error("<archive>", source))
}

/// A reader that yields exactly `remaining` more bytes from `inner`: it
/// fails with `UnexpectedEof` if `inner` ends first, and with `InvalidData`
/// if `inner` holds more. The tar header's size is fixed before the first
/// byte, so a mismatch would otherwise write a corrupt archive.
struct Exact<R> {
    inner: R,
    remaining: u64,
}

impl<R> Exact<R> {
    /// Wraps `inner`, which must hold exactly `size` bytes.
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(uninstrumented_fn, reason = "one-line constructor")
    )]
    fn new(inner: R, size: u64) -> Self {
        Self {
            inner,
            remaining: size,
        }
    }
}

impl<R: Read> Read for Exact<R> {
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(
            uninstrumented_fn,
            reason = "per-read adapter in the tarball write loop: a span per chunk is hot-loop cost"
        )
    )]
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.remaining == 0 {
            // The size is reached: one more byte means the source is longer.
            let mut probe = [0u8; 1];
            return match self.inner.read(&mut probe)? {
                0 => Ok(0),
                _ => Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "the file is longer than its recorded size",
                )),
            };
        }
        let want = usize::try_from(self.remaining).map_or(buf.len(), |left| left.min(buf.len()));
        let read = self.inner.read(&mut buf[..want])?;
        if read == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "the file is shorter than its recorded size",
            ));
        }
        self.remaining -= read as u64;
        Ok(read)
    }
}

/// A reader that fails once more than `remaining` bytes pass through it, and
/// remembers that it did.
struct Capped<R> {
    inner: R,
    remaining: u64,
    exceeded: bool,
}

impl<R: Read> Read for Capped<R> {
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(
            uninstrumented_fn,
            reason = "per-read adapter in the tarball read loop: a span per chunk is hot-loop cost"
        )
    )]
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let read = self.inner.read(buf)?;
        match self.remaining.checked_sub(read as u64) {
            Some(left) => {
                self.remaining = left;
                Ok(read)
            }
            None => {
                self.exceeded = true;
                Err(io::Error::other("uncompressed size limit exceeded"))
            }
        }
    }
}

/// The refusal for an import (tarball or directory) past `max_bytes`.
#[tracing::instrument(level = "trace", skip_all)]
fn too_large(max_bytes: u64) -> OkfError {
    OkfError::ImportRefused {
        problems: vec![format!(
            "the import exceeds the {max_bytes}-byte limit (max_import_bytes)"
        )],
    }
}

/// The refusal for input that is not a `.tar.gz` (or is a corrupt one).
#[tracing::instrument(level = "trace", skip_all)]
fn not_an_archive(error: io::Error) -> OkfError {
    OkfError::ImportRefused {
        problems: vec![format!("not a readable .tar.gz: {error}")],
    }
}

/// An export write failure, naming the entry being written.
#[tracing::instrument(level = "trace", skip_all)]
fn export_error(path: &str, source: io::Error) -> OkfError {
    OkfError::Io {
        path: path.to_string(),
        source,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    const NO_LIMIT: u64 = u64::MAX;

    fn stored(content: &[u8], executable: bool) -> StoredFile {
        StoredFile {
            content: content.to_vec(),
            executable,
        }
    }

    fn modified() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 11, 2, 12, 0, 0).unwrap()
    }

    fn export<'a>(path: &'a str, content: &'a [u8], executable: bool) -> ExportFile<'a> {
        ExportFile {
            path,
            content: content.into(),
            executable,
            modified: modified(),
        }
    }

    /// A tarball built entry by entry with raw header names, as a hostile or
    /// foreign tool might write it.
    fn raw_tarball(entries: &[(EntryType, &[u8], u32, &[u8])]) -> Vec<u8> {
        let mut builder = Builder::new(GzEncoder::new(Vec::new(), Compression::default()));
        for (entry_type, name, mode, content) in entries {
            let mut header = Header::new_ustar();
            header.set_entry_type(*entry_type);
            header.as_old_mut().name[..name.len()].copy_from_slice(name);
            header.set_size(content.len() as u64);
            header.set_mode(*mode);
            if matches!(entry_type, EntryType::Symlink | EntryType::Link) {
                header.set_link_name("index.md").unwrap();
            }
            header.set_cksum();
            builder.append(&header, *content).unwrap();
        }
        builder.into_inner().unwrap().finish().unwrap()
    }

    /// The problems of a refused import (panics on anything else).
    fn problems(result: Result<Files, OkfError>) -> Vec<String> {
        match result {
            Err(OkfError::ImportRefused { problems }) => problems,
            other => panic!("expected ImportRefused, got {other:?}"),
        }
    }

    #[test]
    fn an_export_reads_back_exactly() {
        let long = format!("{}/x.md", "d".repeat(300));
        let files = [
            export("index.md", b"# Index\n", false),
            export("tools/run.sh", b"#!/bin/sh\n\0\xff", true),
            export(&long, b"long", false),
        ];

        let tarball = write_tarball(Vec::new(), files).unwrap();
        let read = read_tarball(tarball.as_slice(), NO_LIMIT).unwrap();

        assert_eq!(read.len(), 3);
        assert_eq!(read["index.md"], stored(b"# Index\n", false));
        assert_eq!(read["tools/run.sh"], stored(b"#!/bin/sh\n\0\xff", true));
        assert_eq!(read[long.as_str()], stored(b"long", false));
        // Export writes 0644/0755 and the documents' modification times.
        let mut archive = Archive::new(GzDecoder::new(tarball.as_slice()));
        let modes: Vec<(u32, u64)> = archive
            .entries()
            .unwrap()
            .map(|entry| {
                let entry = entry.unwrap();
                (
                    entry.header().mode().unwrap(),
                    entry.header().mtime().unwrap(),
                )
            })
            .collect();
        let mtime = u64::try_from(modified().timestamp()).unwrap();
        assert_eq!(modes, [(0o644, mtime), (0o755, mtime), (0o644, mtime)]);
    }

    #[test]
    fn git_archive_extras_are_skipped_and_modes_decide_the_execute_bit() {
        let tarball = raw_tarball(&[
            (
                EntryType::XGlobalHeader,
                b"pax_global_header",
                0o666,
                b"52 comment=67ca473b\n",
            ),
            (EntryType::Directory, b"infra/", 0o775, b""),
            (EntryType::Regular, b"infra/run.sh", 0o775, b"#!/bin/sh\n"),
            (EntryType::Regular, b"infra/a.md", 0o664, b"# A\n"),
        ]);

        let read = read_tarball(tarball.as_slice(), NO_LIMIT).unwrap();

        assert_eq!(
            read.keys().collect::<Vec<_>>(),
            ["infra/a.md", "infra/run.sh"]
        );
        assert!(read["infra/run.sh"].executable);
        assert!(!read["infra/a.md"].executable);
    }

    #[test]
    fn every_bad_entry_is_listed_and_the_import_refused() {
        let tarball = raw_tarball(&[
            (EntryType::Symlink, b"link", 0o644, b""),
            (EntryType::Link, b"hard", 0o644, b""),
            (EntryType::Fifo, b"fifo", 0o644, b""),
            (EntryType::Char, b"tty", 0o644, b""),
            (EntryType::Regular, b"../escape", 0o644, b""),
            (EntryType::Regular, b"/abs", 0o644, b""),
            (EntryType::Regular, b"bad\xffname", 0o644, b""),
            (EntryType::Regular, b"./a", 0o644, b""),
            (EntryType::Regular, b"a//b", 0o644, b""),
            (EntryType::Regular, b"line\nbreak", 0o644, b""),
            (EntryType::Regular, b"ok.md", 0o644, b"x"),
            (EntryType::Regular, b"ok.md", 0o644, b"y"),
        ]);

        let problems = problems(read_tarball(tarball.as_slice(), NO_LIMIT));

        assert_eq!(problems.len(), 11, "{problems:#?}");
        assert_eq!(problems[0], "link: Symlink entries are not allowed");
        assert_eq!(problems[1], "hard: Link entries are not allowed");
        assert_eq!(problems[2], "fifo: Fifo entries are not allowed");
        assert_eq!(problems[3], "tty: Char entries are not allowed");
        assert!(problems[4].starts_with("../escape: '..'"));
        assert!(problems[5].starts_with("/abs: absolute"));
        assert!(problems[6].starts_with("bad\u{fffd}name: the name is not UTF-8"));
        assert!(problems[7].starts_with("./a: the path is not in normal form"));
        assert!(problems[8].starts_with("a//b: the path is not in normal form"));
        assert_eq!(
            problems[9],
            "line\\nbreak: the name contains a control character"
        );
        assert_eq!(problems[10], "ok.md: appears more than once");
    }

    #[test]
    fn a_nul_in_a_pax_path_is_listed_not_stored() {
        // A local pax header (`x`) whose `path` record carries a NUL, which a
        // ustar name field cannot. The record is "<length> path=<value>\n",
        // the length counting the whole record.
        let record = b"15 path=a\0b.md\n";
        assert_eq!(record.len(), 15);
        let tarball = raw_tarball(&[
            (EntryType::XHeader, b"PaxHeader", 0o644, record),
            (EntryType::Regular, b"placeholder", 0o644, b"x"),
        ]);

        let problems = problems(read_tarball(tarball.as_slice(), NO_LIMIT));

        assert_eq!(
            problems,
            ["a\\0b.md: the name contains a control character"]
        );
    }

    #[test]
    fn every_file_that_is_also_a_directory_is_listed() {
        let tarball = raw_tarball(&[
            (EntryType::Regular, b"a", 0o644, b"file"),
            (
                EntryType::Regular,
                b"a-b.md",
                0o644,
                b"sorts between a and a/",
            ),
            (EntryType::Regular, b"a/b.md", 0o644, b"below a"),
            (EntryType::Regular, b"a/b.md/c.md", 0o644, b"below a/b.md"),
            (EntryType::Regular, b"z.md", 0o644, b"fine"),
        ]);

        let problems = problems(read_tarball(tarball.as_slice(), NO_LIMIT));

        assert_eq!(
            problems,
            [
                "a: is a file and also the directory of another file",
                "a/b.md: is a file and also the directory of another file",
            ]
        );
    }

    #[test]
    fn the_cap_counts_uncompressed_bytes() {
        let big = vec![b'a'; 1024 * 1024];
        let tarball = write_tarball(Vec::new(), [export("big.txt", &big, false)]).unwrap();
        assert!(tarball.len() < 16 * 1024, "compresses well");

        let problems = problems(read_tarball(tarball.as_slice(), 512 * 1024));

        assert_eq!(problems.len(), 1);
        assert!(problems[0].contains("524288-byte limit"), "{problems:?}");
        assert!(read_tarball(tarball.as_slice(), 4 * 1024 * 1024).is_ok());
    }

    #[test]
    fn garbage_is_not_an_archive() {
        let problems = problems(read_tarball(&b"not a tarball"[..], NO_LIMIT));

        assert_eq!(problems.len(), 1);
        assert!(
            problems[0].starts_with("not a readable .tar.gz"),
            "{problems:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_directory_reads_every_file_but_git_and_caches() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let write = |path: &str, content: &[u8]| {
            let full = root.join(path);
            std::fs::create_dir_all(full.parent().unwrap()).unwrap();
            std::fs::write(full, content).unwrap();
        };
        write("index.md", b"# Index\n");
        write("tools/run.sh", b"#!/bin/sh\n");
        write("img/logo.png", b"\x89PNG\0\xff");
        write(".claude/skills/s/SKILL.md", b"skill");
        write(".gitattributes", b"log.md merge=union\n");
        write(".git/config", b"[core]");
        write("sub/.git", b"gitdir: elsewhere");
        write("tools/__pycache__/okf.cpython-314.pyc", b"\0");
        write(".worktrees/s1/index.md", b"a session");
        let executable = std::fs::Permissions::from_mode(0o755);
        std::fs::set_permissions(root.join("tools/run.sh"), executable).unwrap();

        let read = read_directory(root, NO_LIMIT).unwrap();

        assert_eq!(
            read.keys().collect::<Vec<_>>(),
            [
                ".claude/skills/s/SKILL.md",
                ".gitattributes",
                "img/logo.png",
                "index.md",
                "tools/run.sh"
            ]
        );
        assert!(read["tools/run.sh"].executable);
        assert!(!read["index.md"].executable);
        assert_eq!(read["img/logo.png"].content, b"\x89PNG\0\xff");
        assert_eq!(
            problems(read_directory(root, 8)),
            ["the import exceeds the 8-byte limit (max_import_bytes)"]
        );
    }

    #[test]
    fn a_directory_exactly_at_the_cap_is_read() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.md"), b"1234").unwrap();
        std::fs::write(dir.path().join("b.md"), b"5678").unwrap();

        assert_eq!(read_directory(dir.path(), 8).unwrap().len(), 2);
        assert!(matches!(
            read_directory(dir.path(), 7),
            Err(OkfError::ImportRefused { .. })
        ));
    }

    /// Reads `bytes` with attachment spooling into a fresh directory.
    fn spooled(bytes: &[u8], max: u64) -> Result<SpooledArchive, OkfError> {
        let dir = tempfile::tempdir().unwrap();
        read_tarball_spooled(bytes, max, dir.path())
    }

    #[test]
    fn read_tarball_spools_attachment_entries() {
        let big: Vec<u8> = (0..=255u8).cycle().take(20 << 20).collect();
        let tarball = write_tarball(
            Vec::new(),
            [
                export("a.md", b"# A\n", false),
                export("a.files/big.bin", &big, false),
                export("a.files/gone.txt.purged.json", b"{}", false),
            ],
        )
        .unwrap();

        let archive = spooled(&tarball, NO_LIMIT).unwrap();

        // Only the concept and the tombstone are in memory.
        let in_memory: usize = archive.files.values().map(|file| file.content.len()).sum();
        assert_eq!(in_memory, "# A\n".len() + 2);
        assert_eq!(
            archive.files.keys().cloned().collect::<Vec<_>>(),
            ["a.files/gone.txt.purged.json", "a.md"]
        );
        let mut spooled = archive.attachments;
        let mut entry = spooled.remove("a.files/big.bin").expect("spooled");
        assert_eq!(entry.len, big.len() as u64);
        let mut read = Vec::new();
        entry.file.read_to_end(&mut read).unwrap();
        assert!(read == big, "the spooled bytes differ");
        assert!(spooled.is_empty());
    }

    #[test]
    fn spooling_off_keeps_every_file_in_memory() {
        let tarball = write_tarball(Vec::new(), [export("a.files/x.bin", b"abc", false)]).unwrap();

        let files = read_tarball(tarball.as_slice(), NO_LIMIT).unwrap();

        assert_eq!(files["a.files/x.bin"].content, b"abc");
    }

    #[test]
    fn a_spooled_entry_still_counts_toward_the_cap() {
        let tarball =
            write_tarball(Vec::new(), [export("a.files/x.bin", &[7u8; 4096], false)]).unwrap();

        assert_eq!(
            problems_of(spooled(&tarball, 1024)),
            ["the import exceeds the 1024-byte limit (max_import_bytes)"]
        );
    }

    #[test]
    fn hostile_names_under_a_files_folder_are_refused_not_spooled() {
        let hostile = raw_tarball(&[
            (EntryType::Regular, b"a.files/../../escape.txt", 0o644, b"x"),
            (EntryType::Regular, b"/etc/a.files/passwd", 0o644, b"x"),
            (EntryType::Regular, b"a.files/ok.txt", 0o644, b"fine"),
            (EntryType::Regular, b"a.files/ok.txt", 0o644, b"twice"),
            (EntryType::Symlink, b"a.files/link", 0o644, b""),
        ]);

        let listed = problems_of(spooled(&hostile, NO_LIMIT));

        assert_eq!(listed.len(), 4, "{listed:?}");
        assert!(listed
            .iter()
            .any(|line| line.contains("appears more than once")));
    }

    /// The problems of a refused spooled read (panics on anything else).
    fn problems_of(result: Result<SpooledArchive, OkfError>) -> Vec<String> {
        match result {
            Err(OkfError::ImportRefused { problems }) => problems,
            Err(other) => panic!("expected ImportRefused, got {other:?}"),
            Ok(_) => panic!("expected ImportRefused, got an archive"),
        }
    }

    #[test]
    fn a_reader_of_the_wrong_size_fails_the_write_instead_of_corrupting_it() {
        let short: Box<dyn Read + Send> = Box::new(&b"abc"[..]);
        let long: Box<dyn Read + Send> = Box::new(&b"abcdef"[..]);
        let entry = |read| ExportFile {
            path: "a.files/x.bin",
            content: ExportContent::Reader { size: 4, read },
            executable: false,
            modified: modified(),
        };

        assert!(write_tarball(Vec::new(), [entry(short)]).is_err());
        assert!(write_tarball(Vec::new(), [entry(long)]).is_err());
    }

    #[test]
    fn a_reader_of_the_right_size_is_written_in_place_of_bytes() {
        let source: Box<dyn Read + Send> = Box::new(&b"abcd"[..]);
        let tarball = write_tarball(
            Vec::new(),
            [ExportFile {
                path: "a.files/x.bin",
                content: ExportContent::Reader {
                    size: 4,
                    read: source,
                },
                executable: false,
                modified: modified(),
            }],
        )
        .unwrap();

        let files = read_tarball(tarball.as_slice(), NO_LIMIT).unwrap();

        assert_eq!(files["a.files/x.bin"].content, b"abcd");
    }

    /// The listing of an archive's files as (path, content, executable).
    fn listing(files: &Files) -> Vec<(String, Vec<u8>, bool)> {
        files
            .iter()
            .map(|(path, file)| (path.clone(), file.content.clone(), file.executable))
            .collect()
    }

    #[hegel::test]
    fn spooling_then_collecting_gives_what_read_tarball_gives(tc: hegel::TestCase) {
        use hegel::generators;
        // Each code is one entry: bit 0 the execute bit, bit 1 whether it
        // sits in a `.files/` folder (so it is spooled), the high bits its bytes.
        let codes: Vec<u8> = tc.draw(
            generators::vecs(generators::integers::<u8>())
                .unique(true)
                .max_size(8),
        );
        let names: Vec<String> = codes
            .iter()
            .enumerate()
            .map(|(index, code)| {
                if code & 2 == 0 {
                    format!("d{index}.md")
                } else {
                    format!("d{index}.files/f.bin")
                }
            })
            .collect();
        let contents: Vec<Vec<u8>> = codes.iter().map(|code| vec![code >> 2; 3]).collect();
        let entries = names
            .iter()
            .zip(&contents)
            .zip(&codes)
            .map(|((name, content), code)| export(name, content, code & 1 == 1));
        let tarball = write_tarball(Vec::new(), entries).unwrap();

        let plain = read_tarball(tarball.as_slice(), 1 << 20).unwrap();
        let collected = spooled(&tarball, 1 << 20).unwrap().into_files().unwrap();
        assert_eq!(listing(&plain), listing(&collected));
    }

    #[test]
    fn read_directory_spooled_spools_attachments_and_counts_them_toward_the_cap() {
        let root = tempfile::tempdir().unwrap();
        let spool = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("a.files")).unwrap();
        std::fs::write(root.path().join("a.md"), b"# A\n").unwrap();
        std::fs::write(root.path().join("a.files/x.bin"), b"abcdef").unwrap();

        let archive = read_directory_spooled(root.path(), 100, spool.path()).unwrap();
        let over = read_directory_spooled(root.path(), 8, spool.path());

        assert_eq!(archive.files.keys().collect::<Vec<_>>(), ["a.md"]);
        assert_eq!(archive.attachments["a.files/x.bin"].len, 6);
        assert!(matches!(over, Err(OkfError::ImportRefused { .. })));
    }
}
