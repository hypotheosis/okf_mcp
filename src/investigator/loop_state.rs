//! `run-loop`'s own state: the loop lock, the cursor, and one journal
//! directory per catalog. Journals themselves stay in `JournalStore`.

use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use super::{error::RunnerError, journal::Journal};

/// The loop's lock and state root. Dropping it releases the lock.
#[cfg(target_os = "linux")]
pub struct LoopState {
    directory: std::fs::File,
    _lock: std::fs::File,
    root: PathBuf,
    uid: u32,
}

#[cfg(target_os = "linux")]
impl LoopState {
    /// Open (creating if needed) `state_dir`, take its lock, refuse an
    /// unfinished `run-once` journal there, and create `catalogs/`.
    ///
    /// # Errors
    /// `Busy` when another loop or `run-once` holds the lock; `Journal` for an
    /// unfinished legacy journal; `Permission` for unsafe ownership or modes.
    #[tracing::instrument(level = "debug", skip_all)]
    pub fn open(state_dir: &Path) -> Result<Self, RunnerError> {
        use super::journal::{
            anchored, parse_uid, private_file, private_metadata, state_directory, take_lock,
        };
        let status =
            std::fs::read_to_string("/proc/self/status").map_err(|_| RunnerError::Permission)?;
        let uid = parse_uid(&status)?;
        let directory = state_directory(state_dir, true, uid)?;
        private_metadata(
            &directory.metadata().map_err(|_| RunnerError::Io)?,
            true,
            uid,
        )?;
        let lock = take_lock(&directory, uid)?;
        if let Some(file) = private_file(&anchored(&directory, "journal.json"), uid)? {
            let legacy: Journal =
                serde_json::from_reader(file).map_err(|_| RunnerError::Journal)?;
            if !legacy.terminal {
                // Finish it with run-once; never move or delete a journal.
                return Err(RunnerError::Journal);
            }
        }
        private_directory(&state_dir.join("catalogs"), uid)?;
        Ok(Self {
            directory,
            _lock: lock,
            root: state_dir.to_owned(),
            uid,
        })
    }

    /// The journal directory of `catalog`: `catalogs/<sha256 hex of the id>`.
    /// Created (0700) if missing.
    #[tracing::instrument(level = "debug", skip_all)]
    pub fn catalog_dir(&self, catalog: &str) -> Result<PathBuf, RunnerError> {
        let path = self.root.join("catalogs").join(hex_sha256(catalog));
        private_directory(&path, self.uid)?;
        Ok(path)
    }

    /// The last catalog served, if any.
    #[tracing::instrument(level = "debug", skip_all)]
    pub fn cursor(&self) -> Result<Option<String>, RunnerError> {
        use std::io::Read;
        let Some(mut file) = super::journal::private_file(
            &super::journal::anchored(&self.directory, "cursor"),
            self.uid,
        )?
        else {
            return Ok(None);
        };
        let mut text = String::new();
        // Catalog ids are short; 4 KiB is far above any valid one.
        (&mut file)
            .take(4_096)
            .read_to_string(&mut text)
            .map_err(|_| RunnerError::Io)?;
        Ok(Some(text).filter(|t| !t.is_empty()))
    }

    /// Record `catalog` as the last served, atomically (temp file, fsync, rename, dir fsync).
    #[tracing::instrument(level = "debug", skip_all)]
    pub fn set_cursor(&self, catalog: &str) -> Result<(), RunnerError> {
        use super::journal::anchored;
        use std::io::Write;
        let mut temporary = tempfile::Builder::new()
            .prefix(".cursor-")
            .permissions(std::os::unix::fs::PermissionsExt::from_mode(0o600))
            .tempfile_in(anchored(&self.directory, ""))
            .map_err(|_| RunnerError::Io)?;
        temporary
            .write_all(catalog.as_bytes())
            .map_err(|_| RunnerError::Io)?;
        temporary
            .as_file()
            .sync_all()
            .map_err(|_| RunnerError::Io)?;
        temporary
            .persist(anchored(&self.directory, "cursor"))
            .map_err(|_| RunnerError::Io)?;
        self.directory.sync_all().map_err(|_| RunnerError::Io)
    }

    /// Scan the per-catalog journals. A journal is unfinished when it is not
    /// terminal and either names a run or holds a pending mutation: a claim
    /// whose response was lost leaves `pending` set with no `run_id`, and only
    /// that catalog's own recovery can settle it, listed or not.
    /// A directory whose journal cannot be
    /// read, does not parse, or names a catalog that does not hash to the
    /// directory is counted in `damaged` and left untouched; it never hides
    /// the other catalogs. (That catalog's own turn fails when `JournalStore`
    /// refuses the same file, and the loop sets the catalog aside.)
    ///
    /// # Errors
    /// `Io` only when `catalogs/` itself cannot be listed.
    #[tracing::instrument(level = "debug", skip_all)]
    pub fn scan(&self) -> Result<JournalScan, RunnerError> {
        let mut scan = JournalScan::default();
        let entries = std::fs::read_dir(self.root.join("catalogs")).map_err(|_| RunnerError::Io)?;
        for entry in entries {
            // `Ok(None)`: no journal yet. `Err`: damaged, counted below.
            match self.read_entry(entry) {
                Ok(Some(journal)) if unfinished_journal(&journal) => {
                    scan.unresolved.push(journal.binding.catalog);
                }
                Ok(_) => {}
                Err(_) => scan.damaged += 1,
            }
        }
        scan.unresolved.sort();
        Ok(scan)
    }

    /// Whether `catalog`'s own journal is unfinished: one file read, for the
    /// loop's after-turn check (a full `scan` per turn would make a lap
    /// O(N^2) journal reads). No journal yet is `false`.
    ///
    /// # Errors
    /// `Journal` when the file does not parse or is bound to another
    /// catalog; `Io` when it cannot be read.
    #[tracing::instrument(level = "debug", skip_all)]
    pub fn unfinished(&self, catalog: &str) -> Result<bool, RunnerError> {
        let path = self
            .root
            .join("catalogs")
            .join(hex_sha256(catalog))
            .join("journal.json");
        let Some(file) = super::journal::private_file(&path, self.uid)? else {
            return Ok(false);
        };
        let journal: Journal = serde_json::from_reader(file).map_err(|_| RunnerError::Journal)?;
        if journal.binding.catalog != catalog {
            return Err(RunnerError::Journal);
        }
        Ok(unfinished_journal(&journal))
    }

    // One `catalogs/` entry's journal, checked against the directory name.
    #[tracing::instrument(level = "trace", skip_all)]
    fn read_entry(
        &self,
        entry: std::io::Result<std::fs::DirEntry>,
    ) -> Result<Option<Journal>, RunnerError> {
        let entry = entry.map_err(|_| RunnerError::Io)?;
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| RunnerError::Journal)?;
        let Some(file) =
            super::journal::private_file(&entry.path().join("journal.json"), self.uid)?
        else {
            return Ok(None);
        };
        let journal: Journal = serde_json::from_reader(file).map_err(|_| RunnerError::Journal)?;
        if hex_sha256(&journal.binding.catalog) != name {
            return Err(RunnerError::Journal);
        }
        Ok(Some(journal))
    }
}

/// Create `path` (0700) if missing and require it to be private: owned by
/// the runner with mode 0700. `state_directory` alone only checks that the
/// ancestors are trusted, so it accepts an existing 0755 or root-owned
/// directory that `JournalStore::open` would reject later.
///
/// # Errors
/// `Permission` when the directory is not runner-owned and 0700; `Io` when
/// its metadata cannot be read.
#[cfg(target_os = "linux")]
#[tracing::instrument(level = "trace", skip_all)]
fn private_directory(path: &Path, uid: u32) -> Result<(), RunnerError> {
    let directory = super::journal::state_directory(path, true, uid)?;
    super::journal::private_metadata(
        &directory.metadata().map_err(|_| RunnerError::Io)?,
        true,
        uid,
    )
}

/// What a scan of the per-catalog journal directories found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct JournalScan {
    /// Catalogs whose journals hold an unfinished run, sorted by id.
    pub unresolved: Vec<String>,
    /// Directories whose journal is unreadable, unparsable or bound to
    /// another catalog. Never modified by the loop.
    pub damaged: usize,
}

/// Unsupported platform: `run-loop` fails before touching any state.
#[cfg(not(target_os = "linux"))]
pub struct LoopState;
#[cfg(not(target_os = "linux"))]
impl LoopState {
    pub fn open(_: &Path) -> Result<Self, RunnerError> {
        Err(RunnerError::Config)
    }
    pub fn catalog_dir(&self, _: &str) -> Result<PathBuf, RunnerError> {
        Err(RunnerError::Config)
    }
    pub fn cursor(&self) -> Result<Option<String>, RunnerError> {
        Err(RunnerError::Config)
    }
    pub fn set_cursor(&self, _: &str) -> Result<(), RunnerError> {
        Err(RunnerError::Config)
    }
    pub fn scan(&self) -> Result<JournalScan, RunnerError> {
        Err(RunnerError::Config)
    }
    pub fn unfinished(&self, _: &str) -> Result<bool, RunnerError> {
        Err(RunnerError::Config)
    }
}

/// Whether `journal` holds an unfinished run: not terminal, and either naming
/// a run or holding a pending mutation (a claim whose response was lost has
/// no run id yet). The one definition of "unresolved" for the loop's scan and
/// for `JournalStore`'s re-binding of a finished journal to a rotated key.
///
/// # Arguments
/// * `journal` - the parsed journal.
///
/// # Returns
/// `true` when only that catalog's own recovery may touch the journal.
#[cfg_attr(
    dylint_lib = "hyp_tracing",
    allow(
        uninstrumented_fn,
        reason = "per-element predicate: a pure check called per journal"
    )
)]
pub(super) fn unfinished_journal(journal: &Journal) -> bool {
    !journal.terminal && (journal.run_id.is_some() || journal.pending.is_some())
}

#[tracing::instrument(level = "trace", skip_all)]
fn hex_sha256(value: &str) -> String {
    Sha256::digest(value.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}
#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn root() -> tempfile::TempDir {
        // /var/tmp, like the journal tests: /tmp may be world-writable without
        // the sticky owner rules the trusted-ancestor check wants.
        tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir_in("/var/tmp")
            .unwrap()
    }

    #[test]
    fn cursor_round_trips_and_starts_empty() {
        let dir = root();
        let state = LoopState::open(&dir.path().join("state")).unwrap();
        assert_eq!(state.cursor().unwrap(), None);
        state.set_cursor("beta").unwrap();
        assert_eq!(state.cursor().unwrap().as_deref(), Some("beta"));
    }

    #[test]
    fn a_second_loop_is_busy() {
        let dir = root();
        let _first = LoopState::open(&dir.path().join("state")).unwrap();
        assert_eq!(
            LoopState::open(&dir.path().join("state")).err(),
            Some(RunnerError::Busy)
        );
    }

    #[test]
    fn catalog_dirs_are_hashed_and_private() {
        let dir = root();
        let state = LoopState::open(&dir.path().join("state")).unwrap();
        let path = state.catalog_dir("../x").unwrap();
        assert_eq!(path.parent().unwrap(), dir.path().join("state/catalogs"));
        assert_eq!(path.file_name().unwrap().len(), 64);
        let mode = std::fs::metadata(dir.path().join("state/catalogs"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o7777, 0o700);
    }

    #[test]
    fn an_existing_non_private_catalogs_dir_is_refused() {
        // Arrange: catalogs/ already exists with mode 0755.
        let dir = root();
        let state_dir = dir.path().join("state");
        let state = LoopState::open(&state_dir).unwrap();
        drop(state);
        let catalogs = state_dir.join("catalogs");
        std::fs::set_permissions(&catalogs, std::fs::Permissions::from_mode(0o755)).unwrap();
        // Act / Assert
        assert_eq!(
            LoopState::open(&state_dir).err(),
            Some(RunnerError::Permission)
        );
    }

    #[test]
    fn an_existing_non_private_catalog_dir_is_refused() {
        // Arrange: the hashed directory already exists with mode 0755.
        let dir = root();
        let state = LoopState::open(&dir.path().join("state")).unwrap();
        let path = state.catalog_dir("alpha").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        // Act / Assert
        assert_eq!(state.catalog_dir("alpha"), Err(RunnerError::Permission));
    }

    #[test]
    fn refuses_an_unfinished_legacy_journal_and_accepts_a_finished_one() {
        let dir = root();
        let state_dir = dir.path().join("state");
        std::fs::create_dir(&state_dir).unwrap();
        std::fs::set_permissions(&state_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let journal = |terminal: bool| {
            serde_json::json!({
                "schema_version": 1,
                "binding": {"origin": "https://example.com", "endpoint": "https://example.com/mcp",
                            "catalog": "legacy", "credential_sha256": "00"},
                "run_id": null, "leases": [], "work": [], "pending": null, "receipts": [],
                "invocations": 0, "reserved_microusd": 0,
                "usage": {"input":0,"output":0,"cache_creation":0,"cache_read":0,"cost_microusd":0},
                "accounting_known": true, "terminal": terminal
            })
        };
        let path = state_dir.join("journal.json");
        std::fs::write(&path, journal(false).to_string()).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(
            LoopState::open(&state_dir).err(),
            Some(RunnerError::Journal)
        );
        std::fs::write(&path, journal(true).to_string()).unwrap();
        LoopState::open(&state_dir).unwrap();
    }

    fn binding(catalog: &str) -> crate::investigator::types::Binding {
        crate::investigator::types::Binding {
            origin: "https://example.com".into(),
            endpoint: format!("https://example.com/mcp?catalog={catalog}"),
            catalog: catalog.into(),
            credential_sha256: "a".repeat(64),
        }
    }

    // Write a journal file directly (mode 0600), bypassing JournalStore's
    // transition rules: these tests only need its contents on disk.
    fn write_journal(dir: &Path, catalog: &str, run_id: Option<&str>, terminal: bool) {
        let mut journal = Journal::new(binding(catalog));
        journal.run_id = run_id.map(str::to_owned);
        journal.terminal = terminal;
        save(dir, &journal);
    }

    fn save(dir: &Path, journal: &Journal) {
        let path = dir.join("journal.json");
        std::fs::write(&path, serde_json::to_string(journal).unwrap()).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }

    #[test]
    fn lists_catalogs_with_unfinished_journals() {
        // Arrange
        let dir = root();
        let state = LoopState::open(&dir.path().join("state")).unwrap();
        write_journal(
            &state.catalog_dir("alpha").unwrap(),
            "alpha",
            Some("run-1"),
            false,
        );
        write_journal(
            &state.catalog_dir("done").unwrap(),
            "done",
            Some("run-2"),
            true,
        );
        write_journal(&state.catalog_dir("fresh").unwrap(), "fresh", None, false);
        state.catalog_dir("beta").unwrap();
        // Act / Assert
        assert_eq!(
            state.scan().unwrap(),
            JournalScan {
                unresolved: vec!["alpha".to_string()],
                damaged: 0
            }
        );
    }

    #[test]
    fn unfinished_reads_only_that_catalogs_journal() {
        // Arrange
        let dir = root();
        let state = LoopState::open(&dir.path().join("state")).unwrap();
        write_journal(
            &state.catalog_dir("alpha").unwrap(),
            "alpha",
            Some("run-1"),
            false,
        );
        write_journal(
            &state.catalog_dir("done").unwrap(),
            "done",
            Some("run-2"),
            true,
        );
        write_journal(
            &state.catalog_dir("moved").unwrap(),
            "other",
            Some("run-3"),
            false,
        );
        // Act / Assert
        assert_eq!(state.unfinished("alpha"), Ok(true));
        assert_eq!(state.unfinished("done"), Ok(false));
        assert_eq!(state.unfinished("never-served"), Ok(false));
        assert_eq!(state.unfinished("moved"), Err(RunnerError::Journal));
    }

    #[test]
    fn an_unacknowledged_claim_is_unfinished_even_without_a_run_id() {
        // Arrange: the claim reached the server but its response was lost,
        // and the catalog is no longer listed (the scan never consults the
        // listing; the loop puts unresolved journals first, listed or not).
        use crate::investigator::{
            journal::PendingMutation,
            types::{AllowedTool, ToolRequest},
        };
        let dir = root();
        let state = LoopState::open(&dir.path().join("state")).unwrap();
        let mut journal = Journal::new(binding("gone"));
        journal.pending = Some(PendingMutation {
            request_id: "request-1".into(),
            request: ToolRequest {
                tool: AllowedTool::Claim,
                args: serde_json::json!({}),
            },
        });
        save(&state.catalog_dir("gone").unwrap(), &journal);
        // Act / Assert
        assert_eq!(
            state.scan().unwrap(),
            JournalScan {
                unresolved: vec!["gone".to_string()],
                damaged: 0
            }
        );
    }

    #[test]
    fn a_damaged_journal_is_counted_left_alone_and_does_not_hide_the_others() {
        // Arrange: one unparsable journal, one bound to another catalog, and
        // one healthy unfinished journal.
        let dir = root();
        let state = LoopState::open(&dir.path().join("state")).unwrap();
        let broken = state.catalog_dir("broken").unwrap().join("journal.json");
        std::fs::write(&broken, "{not json").unwrap();
        std::fs::set_permissions(&broken, std::fs::Permissions::from_mode(0o600)).unwrap();
        write_journal(
            &state.catalog_dir("moved").unwrap(),
            "other",
            Some("run-1"),
            false,
        );
        write_journal(
            &state.catalog_dir("alpha").unwrap(),
            "alpha",
            Some("run-2"),
            false,
        );
        // Act
        let scan = state.scan().unwrap();
        // Assert: the healthy journal is still found; the damaged ones are
        // counted and their files are unchanged.
        assert_eq!(
            scan,
            JournalScan {
                unresolved: vec!["alpha".to_string()],
                damaged: 2
            }
        );
        assert_eq!(std::fs::read_to_string(&broken).unwrap(), "{not json");
    }
}
