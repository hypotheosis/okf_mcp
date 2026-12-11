//! A directory on one local filesystem as an [`AttachmentStore`].
//!
//! Layout: a key such as `{prefix}/catalogs/7/sha256/<hex>` is the file `root/<key>`.
//! Every file is first written under `root/tmp/` (a staging area that is also where
//! `sweep_tmp` looks for leftovers) and then installed at its final path by `rename`,
//! which is atomic within one filesystem. So a crash never leaves a partial object at a
//! key that a later upload would accept as present (plan, Task 4, review round 20).
//!
//! The filesystem cannot presign, and it has no versions: `delete_all_versions` deletes
//! the file.

// The device check and the directory syncs below use Unix file-system calls.
#[cfg(not(unix))]
compile_error!("the filesystem attachment backend supports Unix targets only");

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use bytes::BytesMut;
use chrono::{DateTime, Utc};
use futures_util::StreamExt;
use tokio::fs;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use url::Url;
use uuid::Uuid;

use super::{AttachmentError, AttachmentStore, BodyHasher, BodyStream, ObjectKey, TmpSweep};
use crate::attachments::manifest::Digest;

/// The size of one chunk read from, or copied through, a file.
const CHUNK: usize = 64 * 1024;

/// The staging directory's name, directly under the root.
const STAGING_DIR: &str = "tmp";

/// An [`AttachmentStore`] over a directory.
#[derive(Debug)]
pub struct FilesystemStore {
    root: PathBuf,
    /// `{prefix}/tmp/` as a relative path: where upload objects live.
    tmp_objects: PathBuf,
    /// Test seam: stop a `promote` copy after this many bytes, as a crash would.
    #[cfg(test)]
    promote_fault_after: std::sync::Mutex<Option<u64>>,
    /// Test seam: make the next `install` fail after its `rename`, as a directory sync can.
    #[cfg(test)]
    sync_fault: std::sync::atomic::AtomicBool,
}

impl FilesystemStore {
    /// Opens `root` as a bucket whose keys start with `prefix`.
    ///
    /// Blocking: a few file-system calls, made once when the bucket's client is built.
    /// Call it from `spawn_blocking` in async code.
    ///
    /// # Arguments
    /// * `root` - an existing, writable directory on one filesystem.
    /// * `prefix` - the bucket's key prefix (may be empty); a plain relative path.
    ///
    /// # Returns
    /// The store.
    ///
    /// # Errors
    /// [`AttachmentError::Unavailable`] when `root` is not an existing writable directory,
    /// when `prefix` is not a plain relative path, or when `root/tmp/` or `root/{prefix}` is on
    /// another device than `root`, so a `rename` between them could fail.
    #[tracing::instrument(level = "debug", skip_all)]
    pub fn new(root: &Path, prefix: &str) -> Result<Self, AttachmentError> {
        Self::open_with(root, prefix, device_of)
    }

    /// [`FilesystemStore::new`] with the device probe supplied, so a test can report two
    /// devices.
    #[tracing::instrument(level = "trace", skip_all)]
    fn open_with(
        root: &Path,
        prefix: &str,
        device: impl Fn(&Path) -> std::io::Result<u64>,
    ) -> Result<Self, AttachmentError> {
        // Messages are fixed text: an I/O error's message can name a path.
        let unusable = |what: &str| AttachmentError::Unavailable(format!("root {what}"));
        let tmp_prefix = ObjectKey::tmp_prefix(prefix);
        let plain = tmp_prefix
            .trim_end_matches('/')
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != ".." && !part.contains('\\'));
        if !plain || Path::new(&tmp_prefix).is_absolute() {
            return Err(AttachmentError::Unavailable(
                "prefix is not a plain relative path".to_string(),
            ));
        }
        if !std::fs::metadata(root).is_ok_and(|meta| meta.is_dir()) {
            return Err(unusable("is not an existing directory"));
        }
        let staging = root.join(STAGING_DIR);
        // Installing a key creates directories under the root and under `root/{prefix}`, so
        // prove those writable too, not only the staging directory: create the prefix
        // directory, then write (and remove) a probe file in each of the three.
        let content = root.join(prefix.trim_matches('/'));
        for dir in [&staging, &content, &root.to_path_buf()] {
            std::fs::create_dir_all(dir).map_err(|_| unusable("is not writable"))?;
            let probe = dir.join(format!("probe-{}", Uuid::new_v4()));
            std::fs::write(&probe, b"").map_err(|_| unusable("is not writable"))?;
            // Best effort: a leftover probe is swept like any other staging file.
            std::fs::remove_file(&probe).ok();
        }
        let on_root = device(root).map_err(|_| unusable("cannot be inspected"))?;
        // A `rename` from the staging directory into the content tree fails with `EXDEV` when
        // they are on different devices, so compare the root with both.
        for dir in [&staging, &content] {
            let on_dir = device(dir).map_err(|_| unusable("cannot be inspected"))?;
            if on_dir != on_root {
                return Err(AttachmentError::Unavailable(
                    "root, root/tmp and root/{prefix} are on different devices".to_string(),
                ));
            }
        }
        Ok(Self {
            root: root.to_path_buf(),
            tmp_objects: PathBuf::from(tmp_prefix),
            #[cfg(test)]
            promote_fault_after: std::sync::Mutex::new(None),
            #[cfg(test)]
            sync_fault: std::sync::atomic::AtomicBool::new(false),
        })
    }

    /// The file for `key`. Safe to join: the prefix was checked at construction and the rest
    /// of a key is numbers, hex and a uuid.
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(uninstrumented_fn, reason = "one-line path join")
    )]
    fn path_of(&self, key: &ObjectKey) -> PathBuf {
        self.root.join(key.as_str())
    }

    /// A fresh path under the staging directory.
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(uninstrumented_fn, reason = "one-line path join")
    )]
    fn staging_path(&self, kind: &str) -> PathBuf {
        self.root
            .join(STAGING_DIR)
            .join(format!("{kind}-{}", Uuid::new_v4()))
    }

    /// Moves the finished staging file `staging` to `target`, creating its directories,
    /// and makes the move durable. Removes `staging` when anything fails.
    ///
    /// If the `rename` succeeded and a later directory sync fails, the object already sits at
    /// `target`. With `discard_on_failure` it is removed too (best effort), so a failed
    /// `put_stream` leaves no object; `promote` passes `false` because its target may be
    /// shared content, which a retry then finds and accepts.
    #[tracing::instrument(level = "trace", skip_all)]
    async fn install(
        &self,
        staging: &Path,
        target: &Path,
        discard_on_failure: bool,
    ) -> Result<(), AttachmentError> {
        let result = async {
            let parent = target
                .parent()
                .ok_or_else(|| std::io::Error::other("key has no directory"))?;
            // Find the first ancestor that already exists, before creating anything: every
            // directory from `parent` up to it gains an entry, and each entry must be synced.
            let mut first_existing = parent;
            while !fs::try_exists(first_existing).await? {
                first_existing = first_existing
                    .parent()
                    .ok_or_else(|| std::io::Error::other("key has no existing ancestor"))?;
            }
            fs::create_dir_all(parent).await?;
            // `rename` replaces `target` atomically; both are on one filesystem.
            fs::rename(staging, target).await?;
            #[cfg(test)]
            if self
                .sync_fault
                .swap(false, std::sync::atomic::Ordering::SeqCst)
            {
                return Err(std::io::Error::other("injected sync failure"));
            }
            // Persist the new entries, deepest first, so the object stays reachable after a
            // power loss even when this call created `catalogs/<id>/sha256/`.
            for dir in dirs_to_sync(parent, first_existing) {
                fs::File::open(dir).await?.sync_all().await?;
            }
            Ok::<(), std::io::Error>(())
        }
        .await;
        if let Err(error) = result {
            // Best effort: a file that stays is swept by `sweep_tmp`.
            fs::remove_file(staging).await.ok();
            if discard_on_failure {
                fs::remove_file(target).await.ok();
            }
            return Err(AttachmentError::from_io(&error));
        }
        Ok(())
    }

    /// Writes `body` to the new file `staging`, hashing as it goes.
    #[tracing::instrument(level = "trace", skip_all)]
    async fn write_body(
        staging: &Path,
        mut body: BodyStream,
        max: u64,
    ) -> Result<(Digest, u64), AttachmentError> {
        let mut file = fs::File::create(staging)
            .await
            .map_err(|error| AttachmentError::from_io(&error))?;
        let mut hasher = BodyHasher::new(max);
        while let Some(chunk) = body.next().await {
            let chunk = chunk.map_err(|error| AttachmentError::from_io(&error))?;
            hasher.push(&chunk)?;
            file.write_all(&chunk)
                .await
                .map_err(|error| AttachmentError::from_io(&error))?;
        }
        file.sync_all()
            .await
            .map_err(|error| AttachmentError::from_io(&error))?;
        Ok(hasher.finish())
    }

    /// Copies `source` into the new file `staging`, a chunk at a time, and syncs it.
    #[tracing::instrument(level = "trace", skip_all)]
    async fn copy_to_staging(&self, source: &Path, staging: &Path) -> Result<(), AttachmentError> {
        let mut input = fs::File::open(source).await.map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                AttachmentError::NotFound
            } else {
                AttachmentError::from_io(&error)
            }
        })?;
        let mut output = fs::File::create(staging)
            .await
            .map_err(|error| AttachmentError::from_io(&error))?;
        let mut buffer = vec![0u8; CHUNK];
        #[cfg(test)]
        let mut copied = 0u64;
        loop {
            let read = input
                .read(&mut buffer)
                .await
                .map_err(|error| AttachmentError::from_io(&error))?;
            if read == 0 {
                break;
            }
            #[cfg(test)]
            if self.fault_due(copied) {
                // A crash: the partial staging file stays, as it would.
                return Err(AttachmentError::Unavailable("injected fault".to_string()));
            }
            output
                .write_all(&buffer[..read])
                .await
                .map_err(|error| AttachmentError::from_io(&error))?;
            #[cfg(test)]
            {
                copied += u64::try_from(read).unwrap_or(u64::MAX);
            }
        }
        output
            .sync_all()
            .await
            .map_err(|error| AttachmentError::from_io(&error))
    }

    /// Whether the test fault fires now; it fires once.
    #[cfg(test)]
    fn fault_due(&self, copied: u64) -> bool {
        let mut limit = self
            .promote_fault_after
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match *limit {
            Some(after) if copied >= after => {
                *limit = None;
                true
            }
            _ => false,
        }
    }

    /// Removes the files under `dir` last modified before `older_than`; returns how many.
    ///
    /// The age is the file's modification time, so a `put-*` staging file of an upload that
    /// has stalled for longer than the sweep window is removed under it, and that upload
    /// then fails at its `rename`. The sweep age therefore bounds how long an upload may
    /// stall: choose it well above `transfer_timeout` (plan P8).
    #[tracing::instrument(level = "trace", skip_all)]
    async fn sweep_dir(dir: &Path, older_than: SystemTime) -> Result<u64, AttachmentError> {
        let mut entries = match fs::read_dir(dir).await {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
            Err(error) => return Err(AttachmentError::from_io(&error)),
        };
        let mut removed = 0u64;
        while let Some(entry) = entries
            .next_entry()
            .await
            .map_err(|error| AttachmentError::from_io(&error))?
        {
            // An entry that vanishes while we look at it was removed by someone else.
            let Ok(meta) = entry.metadata().await else {
                continue;
            };
            let old = meta.modified().is_ok_and(|modified| modified < older_than);
            if meta.is_file() && old && fs::remove_file(entry.path()).await.is_ok() {
                removed += 1;
            }
        }
        Ok(removed)
    }
}

/// The directories whose entries a new file at `parent/<name>` adds or changes: `parent`
/// and each ancestor up to and including `first_existing`, deepest first.
///
/// # Arguments
/// * `parent` - the directory the file is installed in.
/// * `first_existing` - the nearest ancestor of `parent` (or `parent` itself) that existed
///   before the install created the missing ones.
///
/// # Returns
/// The directories to `fsync`.
#[cfg_attr(
    dylint_lib = "hyp_tracing",
    allow(uninstrumented_fn, reason = "pure path walk")
)]
fn dirs_to_sync(parent: &Path, first_existing: &Path) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    for dir in parent.ancestors() {
        dirs.push(dir.to_path_buf());
        if dir == first_existing {
            break;
        }
    }
    dirs
}

/// The device a path is on (`st_dev`).
#[cfg_attr(
    dylint_lib = "hyp_tracing",
    allow(uninstrumented_fn, reason = "one syscall wrapper")
)]
fn device_of(path: &Path) -> std::io::Result<u64> {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(path).map(|meta| meta.dev())
}

#[async_trait]
impl AttachmentStore for FilesystemStore {
    #[tracing::instrument(level = "debug", skip_all)]
    async fn put_stream(
        &self,
        key: &ObjectKey,
        body: BodyStream,
        max: u64,
    ) -> Result<(Digest, u64), AttachmentError> {
        let staging = self.staging_path("put");
        match Self::write_body(&staging, body, max).await {
            Ok(outcome) => {
                self.install(&staging, &self.path_of(key), true).await?;
                Ok(outcome)
            }
            Err(error) => {
                // No object is left behind, not even a partial file.
                fs::remove_file(&staging).await.ok();
                Err(error)
            }
        }
    }

    #[tracing::instrument(level = "debug", skip_all)]
    async fn promote(&self, from: &ObjectKey, to: &ObjectKey) -> Result<(), AttachmentError> {
        let target = self.path_of(to);
        // The caller holds the digest lock, so nothing else installs `to` between this
        // check and the rename below.
        if fs::try_exists(&target)
            .await
            .map_err(|error| AttachmentError::from_io(&error))?
        {
            return Ok(());
        }
        let staging = self.staging_path("promote");
        // A failed copy leaves its partial staging file, as a crash would; `sweep_tmp`
        // reclaims it. The target is never touched until the copy is whole and synced.
        self.copy_to_staging(&self.path_of(from), &staging).await?;
        self.install(&staging, &target, false).await
    }

    #[tracing::instrument(level = "debug", skip_all)]
    async fn head(&self, key: &ObjectKey) -> Result<Option<u64>, AttachmentError> {
        match fs::metadata(self.path_of(key)).await {
            Ok(meta) if meta.is_file() => Ok(Some(meta.len())),
            Ok(_) => Ok(None),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(AttachmentError::from_io(&error)),
        }
    }

    #[tracing::instrument(level = "debug", skip_all)]
    async fn get_stream(&self, key: &ObjectKey) -> Result<BodyStream, AttachmentError> {
        let file = fs::File::open(self.path_of(key)).await.map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                AttachmentError::NotFound
            } else {
                AttachmentError::from_io(&error)
            }
        })?;
        // `unfold` builds a stream from a state and an async step: each step reads one
        // chunk, and ends the stream at end-of-file or after an error.
        Ok(Box::pin(futures_util::stream::unfold(
            Some(file),
            |state| async move {
                let mut file = state?;
                let mut buffer = BytesMut::with_capacity(CHUNK);
                match file.read_buf(&mut buffer).await {
                    Ok(0) => None,
                    Ok(_) => Some((Ok(buffer.freeze()), Some(file))),
                    Err(error) => Some((Err(error), None)),
                }
            },
        )))
    }

    #[tracing::instrument(level = "debug", skip_all)]
    async fn delete_all_versions(&self, key: &ObjectKey) -> Result<(), AttachmentError> {
        match fs::remove_file(self.path_of(key)).await {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(AttachmentError::from_io(&error)),
        }
    }

    #[tracing::instrument(level = "debug", skip_all)]
    async fn presign_get(
        &self,
        _key: &ObjectKey,
        _signed_at: DateTime<Utc>,
        _ttl: Duration,
        _disposition: &str,
    ) -> Result<Option<Url>, AttachmentError> {
        Ok(None)
    }

    #[tracing::instrument(level = "debug", skip_all)]
    async fn sweep_tmp(&self, older_than: DateTime<Utc>) -> Result<TmpSweep, AttachmentError> {
        let cutoff = SystemTime::from(older_than);
        let staging = self.root.join(STAGING_DIR);
        let objects = self.root.join(&self.tmp_objects);
        let mut versions_deleted = Self::sweep_dir(&staging, cutoff).await?;
        // With an empty prefix the two directories are one; do not sweep it twice.
        if objects != staging {
            versions_deleted += Self::sweep_dir(&objects, cutoff).await?;
        }
        Ok(TmpSweep {
            versions_deleted,
            uploads_aborted: 0,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::attachments::store::conformance::{chunked, read_all, sha256, Fixture};
    use bytes::Bytes;

    crate::attachment_store_conformance!(async {
        let dir = tempfile::tempdir().expect("temp dir");
        let store = FilesystemStore::new(dir.path(), "bucket-prefix").expect("opens");
        Fixture::new(store, "bucket-prefix").keeping(dir)
    });

    fn open(prefix: &str) -> (tempfile::TempDir, FilesystemStore) {
        let dir = tempfile::tempdir().expect("temp dir");
        let store = FilesystemStore::new(dir.path(), prefix).expect("opens");
        (dir, store)
    }

    fn staging_files(dir: &tempfile::TempDir, kind: &str) -> usize {
        std::fs::read_dir(dir.path().join(STAGING_DIR))
            .expect("staging dir")
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().starts_with(kind))
            .count()
    }

    #[test]
    fn construction_refuses_what_is_not_a_writable_directory() {
        let dir = tempfile::tempdir().expect("temp dir");
        let missing = dir.path().join("missing");
        assert!(FilesystemStore::new(&missing, "").is_err());
        let file = dir.path().join("file");
        std::fs::write(&file, b"x").expect("writes");
        assert!(FilesystemStore::new(&file, "").is_err());
    }

    #[test]
    fn construction_refuses_a_root_whose_staging_directory_alone_is_writable() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("temp dir");
        std::fs::create_dir(dir.path().join(STAGING_DIR)).expect("staging");
        let mode = |path: &Path, bits: u32| {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(bits)).expect("chmod");
        };
        mode(&dir.path().join(STAGING_DIR), 0o777);
        mode(dir.path(), 0o555);
        // A superuser ignores the mode bits, so there is nothing to refuse.
        let superuser = std::fs::write(dir.path().join("probe"), b"").is_ok();
        let result = FilesystemStore::new(dir.path(), "p");
        // Restore the mode so the temp dir can be deleted.
        mode(dir.path(), 0o755);
        if !superuser {
            assert!(result.is_err(), "a read-only root must be refused");
        }
    }

    #[test]
    fn construction_refuses_a_prefix_that_leaves_the_root() {
        let dir = tempfile::tempdir().expect("temp dir");
        for prefix in ["../outside", "a/../b", "a//b", "./x", "a\\b"] {
            assert!(
                FilesystemStore::new(dir.path(), prefix).is_err(),
                "{prefix} must be refused"
            );
        }
        assert!(FilesystemStore::new(dir.path(), "/a/b/").is_ok());
    }

    #[test]
    fn filesystem_store_refuses_a_root_spanning_two_devices() {
        let dir = tempfile::tempdir().expect("temp dir");
        let root = dir.path().to_path_buf();
        // The probe reports a different device for the staging directory.
        let split = |path: &Path| Ok(if path == root { 1 } else { 2 });
        let error = FilesystemStore::open_with(dir.path(), "", split).expect_err("two devices");
        assert!(error.to_string().contains("different devices"), "{error}");
        // The same device everywhere is accepted.
        FilesystemStore::open_with(dir.path(), "", |_| Ok(1)).expect("one device");
    }

    #[test]
    fn a_content_directory_on_another_device_is_refused() {
        let dir = tempfile::tempdir().expect("temp dir");
        let content = dir.path().join("p");
        // Only the content directory reports another device.
        let split = |path: &Path| Ok(if path == content { 2 } else { 1 });
        let error = FilesystemStore::open_with(dir.path(), "p", split).expect_err("split");
        assert!(error.to_string().contains("different devices"), "{error}");
    }

    #[test]
    fn every_new_directory_and_the_first_existing_one_are_synced() {
        let root = Path::new("/r");
        let parent = Path::new("/r/p/catalogs/7/sha256");
        let dirs = dirs_to_sync(parent, root);
        assert_eq!(
            dirs,
            [
                "/r/p/catalogs/7/sha256",
                "/r/p/catalogs/7",
                "/r/p/catalogs",
                "/r/p",
                "/r"
            ]
            .map(PathBuf::from)
        );
        // When only the leaf is new, its parent is the first existing directory.
        let dirs = dirs_to_sync(parent, Path::new("/r/p/catalogs/7"));
        assert_eq!(dirs.len(), 2);
        // An existing directory syncs only itself.
        assert_eq!(dirs_to_sync(parent, parent), vec![parent.to_path_buf()]);
    }

    #[tokio::test]
    async fn installing_under_new_directories_succeeds_and_is_reachable() {
        let (_dir, store) = open("p");
        let key = ObjectKey::blob("p", 9, &sha256(b"x"));
        store
            .put_stream(&key, chunked(b"x", 1), 10)
            .await
            .expect("puts under catalogs/9/sha256/");
        assert_eq!(store.head(&key).await.expect("heads"), Some(1));
    }

    #[tokio::test]
    async fn a_put_whose_directory_sync_fails_leaves_no_object() {
        let (dir, store) = open("p");
        let key = ObjectKey::tmp("p", Uuid::new_v4());
        store
            .sync_fault
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let error = store
            .put_stream(&key, chunked(b"data", 2), 100)
            .await
            .expect_err("the sync fails");
        assert!(
            matches!(error, AttachmentError::Unavailable(_)),
            "{error:?}"
        );
        assert_eq!(store.head(&key).await.expect("heads"), None);
        assert_eq!(staging_files(&dir, "put-"), 0);
    }

    #[tokio::test]
    async fn a_promote_whose_directory_sync_fails_may_leave_the_target_and_a_retry_accepts_it() {
        let (_dir, store) = open("p");
        let from = ObjectKey::tmp("p", Uuid::new_v4());
        let (digest, _) = store
            .put_stream(&from, chunked(b"shared", 3), 100)
            .await
            .expect("puts");
        let to = ObjectKey::blob("p", 1, &digest);
        store
            .sync_fault
            .store(true, std::sync::atomic::Ordering::SeqCst);
        store.promote(&from, &to).await.expect_err("the sync fails");
        // The complete object stays: it may be shared content, so promote never removes it.
        assert_eq!(store.head(&to).await.expect("heads"), Some(6));
        store
            .promote(&from, &to)
            .await
            .expect("a retry sees the target");
    }

    #[tokio::test]
    async fn presign_is_none() {
        let (_dir, store) = open("");
        let key = ObjectKey::tmp("", Uuid::nil());
        let url = store
            .presign_get(
                &key,
                chrono::Utc::now(),
                Duration::from_secs(60),
                "attachment",
            )
            .await
            .expect("answers");
        assert!(url.is_none());
    }

    #[tokio::test]
    async fn an_interrupted_promote_copy_never_leaves_a_partial_target() {
        let (dir, store) = open("p");
        let data: Vec<u8> = (0..200_000u32).map(|n| (n % 251) as u8).collect();
        let from = ObjectKey::tmp("p", Uuid::new_v4());
        let (digest, _) = store
            .put_stream(&from, chunked(&data, 10_000), u64::MAX)
            .await
            .expect("puts");
        let to = ObjectKey::blob("p", 1, &digest);

        // The copy stops halfway, as a crash would.
        *store.promote_fault_after.lock().expect("lock") = Some(100_000);
        store.promote(&from, &to).await.expect_err("interrupted");
        assert_eq!(store.head(&to).await.expect("heads"), None);
        assert_eq!(
            staging_files(&dir, "promote-"),
            1,
            "the partial copy stays in tmp/"
        );

        // A retry installs the whole object, with the right digest.
        store.promote(&from, &to).await.expect("retried");
        let copied = read_all(&store, &to).await.expect("reads");
        assert_eq!(sha256(&copied), digest);
        assert_eq!(copied.len(), data.len());

        // The leftover is reclaimed by the sweep.
        let swept = store
            .sweep_tmp(Utc::now() + chrono::Duration::hours(1))
            .await
            .expect("sweeps");
        assert!(swept.versions_deleted >= 2, "{swept:?}");
        assert_eq!(staging_files(&dir, "promote-"), 0);
        assert!(store.head(&to).await.expect("heads").is_some());
    }

    #[tokio::test]
    async fn a_failed_put_leaves_no_staging_file() {
        let (dir, store) = open("");
        let key = ObjectKey::tmp("", Uuid::new_v4());
        store
            .put_stream(&key, chunked(&[1u8; 100], 10), 50)
            .await
            .expect_err("over the cap");
        assert_eq!(staging_files(&dir, "put-"), 0);
    }

    #[tokio::test]
    async fn an_empty_prefix_sweeps_each_file_once() {
        let (_dir, store) = open("");
        let key = ObjectKey::tmp("", Uuid::new_v4());
        store
            .put_stream(
                &key,
                super::super::body_from_bytes(Bytes::from_static(b"x")),
                10,
            )
            .await
            .expect("puts");
        let swept = store
            .sweep_tmp(Utc::now() + chrono::Duration::hours(1))
            .await
            .expect("sweeps");
        assert_eq!(swept.versions_deleted, 1);
    }
}
