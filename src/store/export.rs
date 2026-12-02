//! Export (design "Export"): a catalog's live documents as a `.tar.gz`.

use std::io::{Read, Write};
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use chrono::{DateTime, Utc};
use futures_util::StreamExt;
use tokio::time::Instant;
use tokio_util::io::{StreamReader, SyncIoBridge};
use tokio_util::sync::CancellationToken;

use crate::archive::{self, ExportContent, ExportFile};
use crate::attachments::buckets::Buckets;
use crate::attachments::ingest::BucketHandle;
use crate::attachments::manifest::{AttachmentPath, Manifest, TOMBSTONE_SUFFIX};
use crate::attachments::store::{AttachmentError, AttachmentStore, BodyStream, ObjectKey};
use crate::auth::CatalogScope;
use crate::error::OkfError;
use crate::store::audit::{self, Action, AuditActor, Entry, People, Target};
use crate::store::documents::DocumentRow;
use crate::store::{catalogs, documents};
use crate::stores::CatalogDb;

/// [`export_with`] into an anonymous temporary file in `dir`, so the archive,
/// attachment bytes included, never sits in memory (the HTTP route and the
/// command line both use it).
///
/// # Arguments
/// * `db`, `catalog`, `options`, `buckets` - as for [`export_with`].
/// * `dir` - where the temporary file goes (`Config::spool_dir`).
///
/// # Returns
/// The archive's file, rewound to the start (it is unlinked: it vanishes
/// when dropped), its length in bytes, and the catalog generation it holds.
///
/// # Errors
/// As [`export_with`]; [`OkfError::Io`] when the file cannot be created,
/// measured or rewound.
#[tracing::instrument(level = "debug", skip_all)]
pub async fn export_spooled(
    db: &CatalogDb,
    catalog: &str,
    dir: &std::path::Path,
    options: &ExportOptions<'_>,
    buckets: Option<&Buckets>,
) -> Result<(std::fs::File, u64, i64), OkfError> {
    let io = |source| OkfError::Io {
        path: dir.display().to_string(),
        source,
    };
    let file = tempfile::tempfile_in(dir).map_err(io)?;
    let (mut file, generation) = export_with(db, catalog, file, options, buckets).await?;
    file.flush().map_err(io)?;
    let length = file.metadata().map_err(io)?.len();
    std::io::Seek::rewind(&mut file).map_err(io)?;
    Ok((file, length, generation))
}

/// Writes a catalog's live documents to `out` as a `.tar.gz`: no top-level
/// directory, modes 0644/0755, each file's mtime its `updated_at`, and no
/// tombstones.
///
/// In a catalog that is ready for attachments (plan decision P9) an
/// attachment is exported as its bytes at its own path, read from the
/// catalog's bucket as the archive is written; a purged attachment is exported
/// as its tombstone manifest at `<path>.purged.json` (a name no live
/// attachment can have). `buckets` is how the bytes are found: with `None`,
/// a catalog that holds live attachments cannot be exported
/// ([`OkfError::Refused`]).
///
/// The catalog lookup and the document read share one read-only
/// `REPEATABLE READ` transaction, so they see one snapshot (taken by the
/// first query): a catalog deleted concurrently is either unknown (deleted
/// first) or exported whole as it was, never exported empty or half-deleted.
/// Compressing is CPU work and runs on a blocking thread. Each attachment's
/// open and read is bounded by `options.blob_timeout`, and dropping the
/// returned future (the route timed out, the client left) cancels the read:
/// the bucket's stream and `out` are released promptly, not when the bucket
/// next answers.
///
/// Every export is recorded (`catalog.exported`, spec Part 5), whoever asks,
/// scoped to the owner team the read's snapshot saw, in a short transaction
/// of its own once the read has ended and before compressing: a failed record fails the export, so no archive leaves
/// without its entry.
///
/// # Arguments
/// * `db` - the catalog's store.
/// * `catalog` - the catalog's name.
/// * `out` - where to write (a `Vec<u8>`, a file, an HTTP body buffer).
/// * `options` - who exports and when, and the incarnation expected.
/// * `buckets` - the bucket registry, to read attachment bytes from.
///
/// # Returns
/// `out`, with the archive finished, and the catalog generation the archive
/// holds (for `import --expect-generation`).
///
/// # Errors
/// [`OkfError::CatalogNotSelected`] for an unknown catalog;
/// [`OkfError::Busy`] when it is no longer `options.expect_catalog_id`
/// (checked in the snapshot, before any document is read);
/// [`OkfError::Database`]; [`OkfError::Io`] if writing fails, or an
/// attachment's bytes are missing or not the size its manifest records;
/// [`OkfError::AttachmentsUnavailable`] when the bucket cannot be opened.
// `W: Write + Send + 'static`: `out` moves to a blocking thread, so it must
// be safe to send there (`Send`) and must not borrow anything that thread
// could outlive (`'static`). `Vec<u8>` and `File` both qualify.
#[tracing::instrument(level = "debug", skip_all)]
pub async fn export_with<W>(
    db: &CatalogDb,
    catalog: &str,
    out: W,
    options: &ExportOptions<'_>,
    buckets: Option<&Buckets>,
) -> Result<(W, i64), OkfError>
where
    W: Write + Send + 'static,
{
    export_through(db, catalog, out, options, |row| async move {
        let buckets = buckets.ok_or_else(|| OkfError::Refused {
            reason: "this catalog has attachments, and no bucket is configured here to read \
                     their bytes from"
                .to_string(),
        })?;
        BucketHandle::open_named(buckets, &row.bucket).await
    })
    .await
}

/// [`export_with`] without attachment support: for a catalog that is not
/// ready for attachments, and for callers with no bucket registry.
///
/// # Arguments
/// * `db`, `catalog`, `out`, `options` - as for [`export_with`].
///
/// # Returns
/// As [`export_with`].
///
/// # Errors
/// As [`export_with`].
#[tracing::instrument(level = "debug", skip_all)]
pub async fn export<W>(
    db: &CatalogDb,
    catalog: &str,
    out: W,
    options: &ExportOptions<'_>,
) -> Result<(W, i64), OkfError>
where
    W: Write + Send + 'static,
{
    export_with(db, catalog, out, options, None).await
}

/// The export, with the way to open the catalog's bucket given as a function
/// (called only when a live attachment is found), so a test can hand it a
/// bucket it controls.
///
/// # Arguments
/// * `db`, `catalog`, `out`, `options` - as for [`export_with`].
/// * `open_bucket` - opens the bucket of the catalog row it is given.
///
/// # Returns
/// As [`export_with`].
///
/// # Errors
/// As [`export_with`].
// `F: FnOnce(..) -> Fut`: a closure returning a future, called at most once.
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "export.export"))]
pub(crate) async fn export_through<W, F, Fut>(
    db: &CatalogDb,
    catalog: &str,
    out: W,
    options: &ExportOptions<'_>,
    open_bucket: F,
) -> Result<(W, i64), OkfError>
where
    W: Write + Send + 'static,
    F: FnOnce(catalogs::CatalogRow) -> Fut,
    Fut: std::future::Future<Output = Result<BucketHandle, OkfError>>,
{
    let ExportOptions {
        audit,
        now,
        expect_catalog_id,
        blob_timeout,
    } = *options;
    // The registry facts first, on the account database: the catalog's id
    // and its owner team's audit id (the entry belongs to the team that
    // owned what was exported, even if the catalog moves or is deleted
    // before the entry is written). A plain read (every team has its
    // `audit_teams` row from creation, migration 0014), since a read-only
    // transaction cannot run `audit_team_ref`.
    let mut found = catalogs::find(db.accounts().executor(), catalog).await?;
    catalogs::check_incarnation(catalog, found.id, expect_catalog_id)?;
    let team: Option<i64> = sqlx::query_scalar(
        "SELECT a.id FROM catalogs c JOIN audit_teams a ON a.team_id = c.owner_team_id \
         WHERE c.id = $1",
    )
    .bind(found.id)
    .fetch_optional(db.accounts().executor())
    .await?;
    let mut tx = db.begin().await?;
    // Must be the store transaction's first statement. Under the default
    // READ COMMITTED each query would see its own snapshot.
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
        .execute(&mut tx)
        .await?;
    // The generation, the readiness and the rows are one snapshot of the store.
    let state: Option<(i64, bool)> = sqlx::query_as(
        "SELECT generation, attachments_ready_at IS NOT NULL FROM catalog_state WHERE id = $1",
    )
    .bind(found.id)
    .fetch_optional(&mut tx)
    .await?;
    let (generation, ready) = state.ok_or_else(|| OkfError::CatalogNotSelected {
        catalog: catalog.to_string(),
    })?;
    found.generation = generation;
    let rows = documents::published(&mut tx, found.id).await?;
    // Nothing was written; ending the transaction now frees its connection
    // before the (possibly long) compression.
    tx.commit().await?;
    let exported = Exported {
        catalog,
        scope: CatalogScope { id: found.id, team },
        generation: found.generation,
        files: rows.len(),
    };
    record_export(db, &exported, audit, now).await?;
    let plans = plan_files(&rows, ready)?;
    // Cancelled when this future is dropped (the HTTP route timed out, the
    // client went away): the blocking writer below cannot be aborted, so every
    // blob read watches this token and fails instead of waiting on the bucket.
    let cancel = CancellationToken::new();
    let _cancel_on_drop = cancel.clone().drop_guard();
    let blobs = if plans.iter().any(|plan| matches!(plan, Plan::Blob { .. })) {
        let row = catalogs::row_by_id(db.accounts().executor(), found.id)
            .await?
            .ok_or_else(|| OkfError::CatalogNotSelected {
                catalog: catalog.to_string(),
            })?;
        Some(Blobs {
            bucket: open_bucket(row).await?,
            catalog_id: found.id,
            runtime: tokio::runtime::Handle::current(),
            blob_timeout,
            cancel: cancel.clone(),
        })
    } else {
        None
    };
    // `move` hands `rows` and `out` to the closure; `ExportFile`s borrow from
    // `rows` inside it, so nothing is copied. The iterator is lazy: a blob's
    // stream opens when the writer reaches it and closes when it is done, so
    // at most one is open at a time.
    let caller = crate::okf::caller::Caller::capture();
    let archive = tokio::task::spawn_blocking(move || {
        let _entered = caller.enter();
        let files = rows.iter().zip(&plans).map(|(row, plan)| match plan {
            Plan::Document => ExportFile {
                path: &row.path,
                content: row.content.as_slice().into(),
                executable: row.executable,
                modified: row.updated_at,
            },
            Plan::Tombstone(path) => ExportFile {
                path,
                content: row.content.as_slice().into(),
                executable: false,
                modified: row.updated_at,
            },
            Plan::Blob { size, digest } => ExportFile {
                path: &row.path,
                content: ExportContent::Reader {
                    size: *size,
                    read: Box::new(BlobReader::new(blobs.as_ref(), *digest)),
                },
                executable: false,
                modified: row.updated_at,
            },
        });
        archive::write_tarball(out, files)
    })
    .await
    // A panic in the blocking task is re-raised here, as if it ran inline
    // (as `import` does).
    .unwrap_or_else(|error| std::panic::resume_unwind(error.into_panic()))?;
    Ok((archive, found.generation))
}

/// How one document is written to the archive.
#[derive(Debug)]
enum Plan {
    /// Its stored bytes, at its path.
    Document,
    /// A purged attachment's manifest, at this path (`<path>.purged.json`).
    Tombstone(String),
    /// A live attachment: `size` bytes of the blob with this digest, at the
    /// manifest's path.
    Blob {
        size: u64,
        digest: crate::attachments::manifest::Digest,
    },
}

/// Decides how each row is written. A catalog that is not ready for
/// attachments writes every row as it is: a `.files/` file there is ordinary
/// content (plan decision P9).
///
/// # Arguments
/// * `rows` - the live documents, in path order.
/// * `ready` - whether the catalog is ready for attachments.
///
/// # Returns
/// One plan per row.
///
/// # Errors
/// [`OkfError::Refused`] naming an attachment path whose document is not a
/// manifest: the export refuses rather than write a file it cannot vouch for.
#[tracing::instrument(level = "trace", skip_all)]
fn plan_files(rows: &[DocumentRow], ready: bool) -> Result<Vec<Plan>, OkfError> {
    rows.iter()
        .map(|row| {
            if !ready || AttachmentPath::parse(&row.path).is_none() {
                return Ok(Plan::Document);
            }
            match Manifest::from_bytes(&row.content)? {
                Manifest::Live { sha256, size, .. } => Ok(Plan::Blob {
                    size,
                    digest: sha256,
                }),
                Manifest::Purged { .. } => {
                    Ok(Plan::Tombstone(format!("{}{TOMBSTONE_SUFFIX}", row.path)))
                }
            }
        })
        .collect::<Result<_, _>>()
        .map_err(|error| match error {
            OkfError::Refused { reason } => OkfError::Refused {
                reason: format!(
                    "an attachment's document is damaged ({reason}); repair it, then export again"
                ),
            },
            other => other,
        })
}

/// The catalog's bucket, as the writing thread reads blobs from it.
struct Blobs {
    bucket: BucketHandle,
    catalog_id: i64,
    /// The server's runtime, to drive the async reads from the blocking thread.
    runtime: tokio::runtime::Handle,
    /// How long one blob may take to open and read.
    blob_timeout: Duration,
    /// Fires when the export is dropped.
    cancel: CancellationToken,
}

/// Where a blob is read from, and the limits on reading it.
struct BlobSource {
    store: Arc<dyn AttachmentStore>,
    key: ObjectKey,
    runtime: tokio::runtime::Handle,
    blob_timeout: Duration,
    cancel: CancellationToken,
}

/// Ends `stream` with an error once `deadline` passes or `cancel` fires, and
/// drops the bucket's stream at once when it does. The read is bounded before
/// it is bridged to the blocking writer, so a stream that never completes
/// cannot hold that thread.
///
/// # Arguments
/// * `stream` - the bucket's body.
/// * `deadline` - when the whole blob must have been read.
/// * `cancel` - fired when the export is dropped.
///
/// # Returns
/// The stream, which yields the body's items, then ends (or fails once).
#[cfg_attr(
    dylint_lib = "hyp_tracing",
    allow(
        uninstrumented_fn,
        reason = "builds a stream; a span per chunk is hot-loop cost"
    )
)]
fn bounded_blob(stream: BodyStream, deadline: Instant, cancel: CancellationToken) -> BodyStream {
    // `unfold` builds a stream from a state and an async step; the state is
    // `None` once the stream has failed, which drops the bucket's stream.
    Box::pin(futures_util::stream::unfold(Some(stream), move |state| {
        let cancel = cancel.clone();
        async move {
            let mut stream = state?;
            let next = tokio::select! {
                biased;
                () = cancel.cancelled() => Some(Err(std::io::Error::new(
                    // Not `Interrupted`: `std::io::copy` retries that, so a cancelled
                        // read would spin on the tripped token forever.
                        std::io::ErrorKind::Other,
                    "the export was cancelled",
                ))),
                timed = tokio::time::timeout_at(deadline, stream.next()) => match timed {
                    Ok(item) => item,
                    Err(_elapsed) => Some(Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "the attachment took too long to read",
                    ))),
                },
            };
            match next? {
                Ok(chunk) => Some((Ok(chunk), Some(stream))),
                Err(error) => Some((Err(error), None)),
            }
        }
    }))
}

/// A blob read as a plain [`Read`] on the archive's blocking thread, opened
/// when the first byte is asked for (so only the file being written holds a
/// connection) and dropped with its file.
struct BlobReader {
    /// The store, key and runtime; `None` is a plan with no bucket (a bug).
    source: Option<BlobSource>,
    /// The open stream, once the first read has made it.
    open: Option<SyncIoBridge<StreamReader<BodyStream, Bytes>>>,
}

impl BlobReader {
    /// A reader for `digest`'s blob in `blobs`' bucket.
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(uninstrumented_fn, reason = "one-line constructor")
    )]
    fn new(blobs: Option<&Blobs>, digest: crate::attachments::manifest::Digest) -> Self {
        Self {
            source: blobs.map(|blobs| BlobSource {
                store: Arc::clone(&blobs.bucket.store),
                key: ObjectKey::blob(&blobs.bucket.prefix, blobs.catalog_id, &digest),
                runtime: blobs.runtime.clone(),
                blob_timeout: blobs.blob_timeout,
                cancel: blobs.cancel.clone(),
            }),
            open: None,
        }
    }
}

impl Read for BlobReader {
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(
            uninstrumented_fn,
            reason = "per-read adapter in the tarball write loop: a span per chunk is hot-loop cost"
        )
    )]
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.open.is_none() {
            let source = self
                .source
                .as_ref()
                .ok_or_else(|| std::io::Error::other("no bucket to read the attachment from"))?;
            let deadline = Instant::now() + source.blob_timeout;
            // On the blocking pool, so `block_on` does not stall a runtime
            // worker. Opening is bounded by the same deadline and token.
            let opened = source.runtime.block_on(async {
                tokio::select! {
                    biased;
                    () = source.cancel.cancelled() => Err(std::io::Error::new(
                        // Not `Interrupted`: `std::io::copy` retries that, so a cancelled
                        // read would spin on the tripped token forever.
                        std::io::ErrorKind::Other,
                        "the export was cancelled",
                    )),
                    timed = tokio::time::timeout_at(deadline, source.store.get_stream(&source.key)) => {
                        match timed {
                            Ok(Ok(stream)) => Ok(stream),
                            Ok(Err(AttachmentError::NotFound)) => Err(std::io::Error::new(
                                std::io::ErrorKind::NotFound,
                                "the attachment's bytes are not in the bucket",
                            )),
                            Ok(Err(other)) => Err(std::io::Error::other(other.to_string())),
                            Err(_elapsed) => Err(std::io::Error::new(
                                std::io::ErrorKind::TimedOut,
                                "the attachment took too long to open",
                            )),
                        }
                    }
                }
            })?;
            let stream = bounded_blob(opened, deadline, source.cancel.clone());
            self.open = Some(SyncIoBridge::new_with_handle(
                StreamReader::new(stream),
                source.runtime.clone(),
            ));
        }
        match self.open.as_mut() {
            Some(reader) => reader.read(buf),
            None => Ok(0),
        }
    }
}

/// How to export.
// `Copy`: a borrow, a timestamp and an id, so `export` copies the fields out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExportOptions<'a> {
    /// Who exports, for the `catalog.exported` entry.
    pub audit: &'a AuditActor,
    /// When (server clock).
    pub now: DateTime<Utc>,
    /// Refuse unless the catalog is still this `catalogs.id`, the
    /// incarnation the caller was admitted to; `None` checks nothing (the
    /// command line).
    pub expect_catalog_id: Option<i64>,
    /// How long one attachment's bytes may take to open and read
    /// (`[attachments].transfer_timeout`, the bound a proxied download has).
    pub blob_timeout: Duration,
}

/// What one export read, as its entry records it: all from the read's
/// snapshot.
struct Exported<'a> {
    /// The catalog's name.
    catalog: &'a str,
    /// Its `catalogs.id` and owner team's audit id when it was read.
    scope: CatalogScope,
    /// The generation the archive holds.
    generation: i64,
    /// How many files it holds.
    files: usize,
}

/// Records `catalog.exported` in a transaction of its own, scoped as the
/// export's snapshot read it. `audit::lock_people` comes first, the lock
/// order every recorder takes; with the team given as its audit id, the
/// entry resolves only the actor (and its credential's owner).
///
/// # Arguments
/// * `db` - the store the export read; the entry is an account row, so it
///   goes through the store handle's account database.
/// * `exported` - what was exported, and its scope then.
/// * `audit` - who exports.
/// * `now` - when.
///
/// # Errors
/// [`OkfError::Database`].
#[tracing::instrument(level = "trace", skip_all, fields(db.system.name = "postgresql", db.operation.name = "export.record_export"))]
async fn record_export(
    db: &CatalogDb,
    exported: &Exported<'_>,
    audit: &AuditActor,
    now: DateTime<Utc>,
) -> Result<(), OkfError> {
    let mut tx = db.accounts().begin().await?;
    audit::lock_people(&mut tx, audit, &People::default()).await?;
    // `into_iter().collect()` turns the `Option` into a zero- or one-item Vec.
    let teams: Vec<i64> = exported.scope.team.into_iter().collect();
    let entry = Entry {
        action: Action::CatalogExported,
        target: Target::Catalog(exported.catalog),
        person: None,
        teams: &teams,
        details: serde_json::json!({
            "generation": exported.generation,
            "files": exported.files,
            "catalog_id": exported.scope.id,
        }),
    };
    audit::record(&mut tx, audit, &entry, now).await?;
    tx.commit().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::archive::Files;
    use crate::db::test_db;
    use crate::okf::workspace::StoredFile;
    use crate::store::import::{import, ImportOptions, ImportScope};
    use chrono::{TimeZone, Utc};
    use sqlx::PgPool;

    fn stored(content: &[u8], executable: bool) -> StoredFile {
        StoredFile {
            content: content.to_vec(),
            executable,
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_export_holds_the_live_documents_exactly() {
        let db = test_db().await;
        let now = Utc.with_ymd_and_hms(2026, 11, 2, 12, 0, 0).unwrap();
        catalogs::create(
            &db.pool,
            &crate::store::catalogs::NewCatalog {
                name: "pg",
                display_name: &crate::labels::DisplayName::default(),
                description: "",
                owner_team: crate::db::TEST_TEAM,
            },
            &crate::store::audit::AuditActor::cli(),
            now,
        )
        .await
        .unwrap();
        let mut files = Files::new();
        files.insert("a.md".into(), stored(b"# A\n", false));
        files.insert("tools/run.sh".into(), stored(b"#!/bin/sh\n\0", true));
        files.insert("gone.md".into(), stored(b"# Gone\n", false));
        let options = ImportOptions {
            replace: false,
            scope: ImportScope::Everything,
            expect_generation: None,
            expect_catalog_id: None,
            actor: "t",
            audit: &crate::store::audit::AuditActor::cli(),
            now,
        };
        import(
            &crate::stores::CatalogDb::main_in(&db.pool),
            "pg",
            files.clone(),
            &options,
        )
        .await
        .unwrap();
        // A later import that changes `a.md` and deletes `gone.md`:
        // `tools/run.sh` keeps its first `updated_at`.
        let later = Utc.with_ymd_and_hms(2026, 11, 2, 13, 0, 0).unwrap();
        files.remove("gone.md");
        files.insert("a.md".into(), stored(b"# A, again\n", false));
        let options = ImportOptions {
            replace: true,
            scope: ImportScope::Everything,
            expect_generation: None,
            expect_catalog_id: None,
            actor: "t",
            audit: &crate::store::audit::AuditActor::cli(),
            now: later,
        };
        import(
            &crate::stores::CatalogDb::main_in(&db.pool),
            "pg",
            files.clone(),
            &options,
        )
        .await
        .unwrap();

        let (tarball, generation) = export(
            &crate::stores::CatalogDb::main_of(&db.pool),
            "pg",
            Vec::new(),
            &ExportOptions {
                audit: &AuditActor::cli(),
                now: Utc::now(),
                expect_catalog_id: None,
                blob_timeout: std::time::Duration::from_secs(300),
            },
        )
        .await
        .unwrap();

        // Two imports wrote, so the archive holds generation 2.
        assert_eq!(generation, 2);
        // The tombstone is not exported; everything else reads back exactly.
        assert_eq!(
            archive::read_tarball(tarball.as_slice(), u64::MAX).unwrap(),
            files
        );
        // Each entry's mtime is its document's `updated_at`.
        let mut entries = tar::Archive::new(flate2::read::GzDecoder::new(tarball.as_slice()));
        let mtimes: Vec<(String, u64)> = entries
            .entries()
            .unwrap()
            .map(|entry| {
                let entry = entry.unwrap();
                let path = entry.path().unwrap().to_string_lossy().into_owned();
                (path, entry.header().mtime().unwrap())
            })
            .collect();
        let seconds = |time: chrono::DateTime<Utc>| u64::try_from(time.timestamp()).unwrap();
        assert_eq!(
            mtimes,
            [
                ("a.md".to_string(), seconds(later)),
                ("tools/run.sh".to_string(), seconds(now)),
            ]
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_cli_export_is_recorded_as_the_cli() {
        let db = test_db().await;
        let now = Utc.with_ymd_and_hms(2026, 11, 13, 12, 0, 0).unwrap();
        catalogs::create(
            &db.pool,
            &catalogs::NewCatalog {
                name: "pg",
                display_name: &crate::labels::DisplayName::default(),
                description: "",
                owner_team: crate::db::TEST_TEAM,
            },
            &AuditActor::cli(),
            now,
        )
        .await
        .unwrap();

        let catalog_id = catalogs::find(&db.pool, "pg").await.unwrap().id;
        let (_, generation) = export(
            &crate::stores::CatalogDb::main_of(&db.pool),
            "pg",
            Vec::new(),
            &ExportOptions {
                audit: &AuditActor::cli(),
                now,
                expect_catalog_id: None,
                blob_timeout: std::time::Duration::from_secs(300),
            },
        )
        .await
        .unwrap();

        let entries = crate::store::audit::testing::entries(&db.pool, "catalog.exported").await;
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].source, "cli");
        assert_eq!(entries[0].target.as_deref(), Some("pg"));
        assert_eq!(entries[0].teams, [crate::db::TEST_USER]);
        assert_eq!(
            entries[0].details,
            serde_json::json!({"generation": generation, "files": 2, "catalog_id": catalog_id})
        );
    }

    /// Creates catalog `pg` (owned by the test user's personal team), team
    /// `family` and user `staff`; returns an actor acting as `staff`, whose
    /// user row a test can hold to stop an export between its read and its
    /// entry (the entry's transaction locks the actor's user first).
    async fn export_race_setup(pool: &PgPool) -> AuditActor {
        let cli = AuditActor::cli();
        catalogs::create(
            pool,
            &catalogs::NewCatalog {
                name: "pg",
                display_name: &crate::labels::DisplayName::default(),
                description: "",
                owner_team: crate::db::TEST_TEAM,
            },
            &cli,
            Utc::now(),
        )
        .await
        .unwrap();
        crate::store::teams::create(
            pool,
            &crate::store::teams::NewTeam {
                name: "family",
                display_name: &crate::labels::DisplayName::default(),
                owner: crate::db::TEST_USER,
            },
            &cli,
            Utc::now(),
        )
        .await
        .unwrap();
        let staff = crate::store::users::NewUser {
            name: "staff",
            display_name: &crate::labels::DisplayName::default(),
        };
        crate::store::users::create(pool, &staff, &cli, Utc::now())
            .await
            .unwrap();
        let staff_id: String = sqlx::query_scalar("SELECT id FROM users WHERE name = 'staff'")
            .fetch_one(pool)
            .await
            .unwrap();
        AuditActor {
            source: crate::store::audit::Source::Console,
            credential: None,
            user_id: Some(staff_id),
            label: "staff".to_string(),
            via: crate::store::audit::Via::Session,
            operator: true,
            provisioner: false,
            ip: None,
        }
    }

    /// Runs an export of `pg` as `actor` while its entry's first lock (the
    /// actor's user row) is held, runs `between` once the export waits on
    /// it, then lets it finish.
    async fn export_across<F, Fut>(pool: &PgPool, actor: AuditActor, between: F)
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        let mut hold = pool.begin().await.unwrap();
        sqlx::query("SELECT 1 FROM users WHERE id = $1 FOR UPDATE")
            .bind(&actor.user_id)
            .execute(&mut *hold)
            .await
            .unwrap();
        let exporting = tokio::spawn({
            let pool = pool.clone();
            async move {
                export(
                    &crate::stores::CatalogDb::main_of(&pool),
                    "pg",
                    Vec::new(),
                    &ExportOptions {
                        audit: &actor,
                        now: Utc::now(),
                        expect_catalog_id: None,
                        blob_timeout: std::time::Duration::from_secs(300),
                    },
                )
                .await
            }
        });
        // The read has committed; the entry waits on the held row.
        crate::http::api::testing::wait_for_lock_waiters(pool, 1).await;
        between().await;
        hold.rollback().await.unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(30), exporting)
            .await
            .expect("the export finishes once the row is released")
            .unwrap()
            .unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_export_belongs_to_the_owner_it_read_even_if_the_catalog_moves_or_goes() {
        let db = test_db().await;
        let actor = export_race_setup(&db.pool).await;
        let pg = catalogs::find(&db.pool, "pg").await.unwrap().id;

        export_across(&db.pool, actor.clone(), || async {
            catalogs::set_owner(&db.pool, "pg", "family", &AuditActor::cli(), Utc::now())
                .await
                .unwrap();
        })
        .await;
        export_across(&db.pool, actor, || async {
            catalogs::delete_settled(&db.pool, "pg", true, &AuditActor::cli(), Utc::now())
                .await
                .unwrap();
        })
        .await;

        let entries = crate::store::audit::testing::entries(&db.pool, "catalog.exported").await;
        let scopes: Vec<(Vec<String>, Option<i64>)> = entries
            .iter()
            .map(|entry| (entry.teams.clone(), entry.details["catalog_id"].as_i64()))
            .collect();
        let family = vec!["family".to_string()];
        assert_eq!(
            scopes,
            [
                (vec![crate::db::TEST_USER.to_string()], Some(pg)),
                (family, Some(pg))
            ],
            "each export with the owner its snapshot saw, the deleted one included"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_export_whose_entry_fails_fails_and_records_nothing() {
        let db = test_db().await;
        catalogs::create(
            &db.pool,
            &catalogs::NewCatalog {
                name: "pg",
                display_name: &crate::labels::DisplayName::default(),
                description: "",
                owner_team: crate::db::TEST_TEAM,
            },
            &AuditActor::cli(),
            Utc::now(),
        )
        .await
        .unwrap();
        crate::http::api::testing::fail_on(&db.pool, "BEFORE INSERT ON audit_entries FOR EACH ROW")
            .await;

        let failed = export(
            &crate::stores::CatalogDb::main_of(&db.pool),
            "pg",
            Vec::new(),
            &ExportOptions {
                audit: &AuditActor::cli(),
                now: Utc::now(),
                expect_catalog_id: None,
                blob_timeout: std::time::Duration::from_secs(300),
            },
        )
        .await;

        crate::http::api::testing::allow(&db.pool, "audit_entries").await;
        assert!(
            matches!(failed, Err(OkfError::Database { .. })),
            "{failed:?}"
        );
        assert!(
            crate::store::audit::testing::entries(&db.pool, "catalog.exported")
                .await
                .is_empty()
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_new_catalog_exports_its_starter_files_and_unknown_ones_fail() {
        let db = test_db().await;
        catalogs::create(
            &db.pool,
            &crate::store::catalogs::NewCatalog {
                name: "pg",
                display_name: &crate::labels::DisplayName::default(),
                description: "",
                owner_team: crate::db::TEST_TEAM,
            },
            &crate::store::audit::AuditActor::cli(),
            Utc::now(),
        )
        .await
        .unwrap();

        let (tarball, generation) = export(
            &crate::stores::CatalogDb::main_of(&db.pool),
            "pg",
            Vec::new(),
            &ExportOptions {
                audit: &AuditActor::cli(),
                now: Utc::now(),
                expect_catalog_id: None,
                blob_timeout: std::time::Duration::from_secs(300),
            },
        )
        .await
        .unwrap();
        let unknown = export(
            &crate::stores::CatalogDb::main_of(&db.pool),
            "nope",
            Vec::new(),
            &ExportOptions {
                audit: &AuditActor::cli(),
                now: Utc::now(),
                expect_catalog_id: None,
                blob_timeout: std::time::Duration::from_secs(300),
            },
        )
        .await;

        // A new catalog holds only its starter files.
        let exported = archive::read_tarball(tarball.as_slice(), u64::MAX).unwrap();
        let paths: Vec<&str> = exported.keys().map(String::as_str).collect();
        assert_eq!(paths, ["index.md", "log.md"]);
        assert_eq!(generation, 0);
        assert!(matches!(unknown, Err(OkfError::CatalogNotSelected { .. })));
    }
}
