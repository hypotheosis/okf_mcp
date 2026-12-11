//! Ingest: bytes in, one transaction (plan Task 8, decisions P4 and P6).
//!
//! The upload route, `attach_inline` and import (Task 13) share this module.
//! It is split in two so a caller can prepare many files and finish them in
//! one store transaction:
//!
//! * [`prepare`] (P4 steps 1 and 2) records an intent row, streams the bytes
//!   to `tmp/{id}`, sniffs the type, captures and scans text, checks the
//!   quota, and records the digest on the intent. It runs outside any
//!   transaction.
//! * [`finalize`] (P4 step 3) runs on the caller's transaction: it takes the
//!   locks, promotes each object to its content key, upserts the blob rows,
//!   moves the captured text and marks the intents finalized.
//! * [`cleanup_tmp`] (P4 step 4) runs after the caller's commit.
//!
//! [`stage`] is the single-file changeset path: all three, around
//! [`crate::write::apply_staged`].

use std::sync::{Arc, Mutex, PoisonError};

use bytes::Bytes;
use chrono::{DateTime, Utc};
use futures_util::StreamExt;
use serde::Serialize;
use uuid::Uuid;

use crate::app::App;
use crate::attachments::buckets::BucketName;
use crate::attachments::lock_digests;
use crate::attachments::manifest::{AttachmentPath, Digest, Manifest};
use crate::attachments::purge_hold;
use crate::attachments::readiness::{try_mark_ready, Readiness};
use crate::attachments::store::{
    body_from_bytes, AttachmentError, AttachmentStore, BodyStream, ObjectKey,
};
use crate::error::OkfError;
use crate::mcp::context::{Pinned, ToolContext};
use crate::okf::analysis::secrets::scan_secrets;
use crate::okf::ops::{AttachmentAuthority, OpOutcome};
use crate::okf::workspace::Workspace;
use crate::store::catalogs::{self, CatalogRow};
use crate::stores::{CatalogDb, StoreTx};
use crate::write::{apply_staged, OpFn, Staged, StoreHook, WriteReport};

/// How much of a body is kept to sniff its type from. `infer` needs at most a
/// few kilobytes; text capture keeps more (up to `text_capture_max`).
const SNIFF_BYTES: usize = 8192;

/// The chunk size a spooled import file is read in.
const FILE_CHUNK: usize = 1 << 20;

/// The type of bytes that are neither a known binary format nor text.
const OCTET_STREAM: &str = "application/octet-stream";

/// The type of bytes that are valid UTF-8 text with no known format.
const PLAIN_TEXT: &str = "text/plain";

/// Where a file's bytes come from.
// An enum is a tagged union: each variant carries its own data.
pub enum Source {
    /// The upload route's body and the cap the grant allows.
    Stream(BodyStream, u64),
    /// `attach_inline`'s decoded bytes (the caller has capped them at `inline_max`).
    Bytes(Bytes),
    /// Import's spooled archive entry (Task 13) and its length, which is its cap.
    File(std::fs::File, u64),
}

impl std::fmt::Debug for Source {
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(uninstrumented_fn, reason = "a Debug impl")
    )]
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never the bytes: only which kind of source this is.
        let kind = match self {
            Source::Stream(..) => "Stream",
            Source::Bytes(_) => "Bytes",
            Source::File(..) => "File",
        };
        formatter
            .debug_struct("Source")
            .field("kind", &kind)
            .finish()
    }
}

/// What a prepared file is for.
#[derive(Debug, Clone, Copy)]
pub struct Target<'a> {
    /// The changeset the file is staged in, if any (import has none).
    pub changeset_id: Option<i64>,
    /// The attachment's catalog path, for the secret scan's error.
    pub path: &'a str,
}

/// One prepared file. Its captured text is on the intent row, not here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Prepared {
    /// The intent row's id, and the name of the `tmp/` object.
    pub intent: Uuid,
    /// The bytes' SHA-256.
    pub sha256: Digest,
    /// The bytes' length.
    pub size: u64,
    /// Whether text was captured (for search).
    pub has_text: bool,
    /// The type sniffed from the bytes, never the client's claim.
    pub media_type_sniffed: String,
}

/// One finalized file: the incarnation its manifest must carry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finalized {
    /// The bytes' SHA-256.
    pub sha256: Digest,
    /// The bytes' length.
    pub size: u64,
    /// The blob row's incarnation (kept when the row existed).
    pub incarnation: Uuid,
}

/// What [`stage`] staged.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StagedAttachment {
    /// The attachment's catalog path, `<concept stem>.files/<name>`.
    pub path: String,
    /// The bytes' SHA-256.
    pub sha256: Digest,
    /// The bytes' length.
    pub size: u64,
}

/// A catalog's bucket as ingest uses it: the store, its key prefix and its
/// name (for errors).
#[derive(Clone)]
pub struct BucketHandle {
    /// The bucket's object store.
    pub store: Arc<dyn AttachmentStore>,
    /// The key prefix inside the bucket.
    pub prefix: String,
    /// The bucket's name.
    pub name: BucketName,
}

impl std::fmt::Debug for BucketHandle {
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(uninstrumented_fn, reason = "a Debug impl")
    )]
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("BucketHandle")
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

impl BucketHandle {
    /// Opens the bucket a catalog keeps its bytes in.
    ///
    /// # Arguments
    /// * `app` - the server, for its bucket registry.
    /// * `catalog` - the catalog.
    ///
    /// # Returns
    /// The handle.
    ///
    /// # Errors
    /// [`OkfError::AttachmentsUnavailable`] when the bucket has no row or
    /// cannot be reached; [`OkfError::Busy`] as [`crate::attachments::buckets::Buckets::get`].
    #[tracing::instrument(level = "debug", skip_all)]
    pub async fn open(app: &App, catalog: &CatalogRow) -> Result<Self, OkfError> {
        // Boxed: inlining this future into the upload path overflows a debug
        // test thread's stack.
        Box::pin(Self::open_named(app.buckets(), &catalog.bucket)).await
    }

    /// Opens a bucket by name (the sweep and catalog cleanup know a catalog's
    /// bucket name, not its registry row).
    ///
    /// # Arguments
    /// * `buckets` - the bucket registry.
    /// * `name` - the bucket.
    ///
    /// # Returns
    /// The handle.
    ///
    /// # Errors
    /// As [`BucketHandle::open`].
    #[tracing::instrument(level = "debug", skip_all)]
    pub async fn open_named(
        buckets: &crate::attachments::buckets::Buckets,
        name: &BucketName,
    ) -> Result<Self, OkfError> {
        let store = buckets.get(name).await?;
        let row = buckets.row(name).await?;
        Ok(Self {
            store,
            prefix: row.prefix,
            name: name.clone(),
        })
    }

    /// Maps a store failure to the API's error, naming this bucket.
    ///
    /// # Arguments
    /// * `result` - what the store returned.
    ///
    /// # Errors
    /// As [`AttachmentError::into_okf`].
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(uninstrumented_fn, reason = "one-line mapping")
    )]
    fn map<T>(&self, result: Result<T, AttachmentError>) -> Result<T, OkfError> {
        result.map_err(|error| error.into_okf(&self.name))
    }
}

/// The catalog's registry row.
///
/// # Arguments
/// * `app` - the server.
/// * `catalog_id` - the catalog's id.
///
/// # Returns
/// The row.
///
/// # Errors
/// [`OkfError::Refused`] when the catalog is gone; [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all)]
pub async fn catalog_row(app: &App, catalog_id: i64) -> Result<CatalogRow, OkfError> {
    catalogs::row_by_id(app.accounts().executor(), catalog_id)
        .await?
        .ok_or_else(|| OkfError::Refused {
            reason: "the catalog no longer exists".to_string(),
        })
}

/// Makes sure the catalog is ready for attachments, running the transition
/// on the first attachment call (plan decision P9).
///
/// # Arguments
/// * `app` - the server.
/// * `catalog` - the catalog.
///
/// # Errors
/// [`OkfError::Refused`] naming the paths that hold ordinary content under a
/// `.files` folder, when the catalog cannot become ready; as
/// [`try_mark_ready`].
#[tracing::instrument(level = "debug", skip_all)]
pub async fn ensure_ready(app: &App, catalog: &CatalogRow) -> Result<(), OkfError> {
    match try_mark_ready(app, catalog).await? {
        Readiness::Ready => Ok(()),
        Readiness::Blocked { paths } => Err(OkfError::Refused {
            reason: format!(
                "this catalog is not ready for attachments: these paths hold ordinary content \
                 under a `.files` folder: {}. Move or delete them, publish, and try again",
                paths.join(", ")
            ),
        }),
    }
}

/// Opens a source as a body and its cap.
///
/// # Arguments
/// * `source` - where the bytes come from.
/// * `max_file_size` - the server's per-file limit, which no source may pass.
///
/// # Returns
/// The body and the most it may carry.
///
/// # Errors
/// [`OkfError::AttachmentTooLarge`] for an inline body already over the limit.
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) fn open_source(
    source: Source,
    max_file_size: u64,
) -> Result<(BodyStream, u64), OkfError> {
    match source {
        Source::Stream(body, cap) => Ok((body, cap.min(max_file_size))),
        Source::Bytes(bytes) => {
            let length = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
            if length > max_file_size {
                return Err(OkfError::AttachmentTooLarge { max: max_file_size });
            }
            Ok((body_from_bytes(bytes), length))
        }
        Source::File(file, length) => {
            // `tokio::fs::File` reads on the blocking pool; `ReaderStream`
            // turns it into a stream of `FILE_CHUNK`-sized chunks, so a big
            // file is never held whole.
            let reader = tokio::fs::File::from_std(file);
            let stream = tokio_util::io::ReaderStream::with_capacity(reader, FILE_CHUNK);
            Ok((Box::pin(stream), length.min(max_file_size)))
        }
    }
}

/// Keeps the first `limit` bytes of a body as it passes.
///
/// # Arguments
/// * `body` - the body to copy from.
/// * `kept` - where the copy goes.
/// * `limit` - the most to keep.
///
/// # Returns
/// A body that yields the same chunks.
#[tracing::instrument(level = "trace", skip_all)]
fn tee(body: BodyStream, kept: Arc<Mutex<Vec<u8>>>, limit: usize) -> BodyStream {
    Box::pin(body.map(move |item| {
        if let Ok(chunk) = &item {
            // A std mutex is fine here: held for one `extend`, never across `.await`.
            let mut buffer = kept.lock().unwrap_or_else(PoisonError::into_inner);
            let room = limit.saturating_sub(buffer.len());
            buffer.extend_from_slice(&chunk[..room.min(chunk.len())]);
        }
        item
    }))
}

/// Whether bytes are text: valid UTF-8 with no NUL. `truncated` means the
/// bytes are only the start of a longer body, so a character cut off at the
/// end is allowed.
///
/// # Arguments
/// * `bytes` - the bytes.
/// * `truncated` - whether more bytes followed.
///
/// # Returns
/// `true` for text.
#[tracing::instrument(level = "trace", skip_all)]
fn looks_like_text(bytes: &[u8], truncated: bool) -> bool {
    if bytes.contains(&0) {
        return false;
    }
    match std::str::from_utf8(bytes) {
        Ok(_) => true,
        // `error_len() == None` is "ran out of bytes mid-character".
        Err(error) => truncated && error.error_len().is_none(),
    }
}

/// The text of a small body: scanned for secrets, and captured for search
/// only when its sniffed type is `text/*`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct BodyText {
    /// The body as UTF-8.
    text: String,
    /// Whether to keep it for search (`attachment_text`).
    capture: bool,
}

/// Sniffs a body's type from its bytes, and takes its text when it is small
/// text.
///
/// The client's `Content-Type` is never an input: a known binary signature
/// wins, else valid UTF-8 is `text/plain`, else `application/octet-stream`.
/// The text is returned whenever the whole body is kept (`size <=
/// capture_max`) and is valid UTF-8 without NUL, whatever type the magic
/// bytes name: a PEM block sniffs as a certificate, and its secret must still
/// be scanned. It is captured for search only when the sniffed type is
/// `text/*`.
///
/// # Arguments
/// * `kept` - the first bytes of the body (all of it when it is small).
/// * `size` - the body's length.
/// * `capture_max` - `[attachments] text_capture_max`.
///
/// # Returns
/// The sniffed type and the body's text, if it is small text.
#[tracing::instrument(level = "debug", skip_all)]
fn classify(kept: Vec<u8>, size: u64, capture_max: u64) -> (String, Option<BodyText>) {
    let whole = u64::try_from(kept.len()).is_ok_and(|kept| kept == size);
    let head = &kept[..kept.len().min(SNIFF_BYTES)];
    let sniffed = match infer::get(head) {
        Some(kind) => kind.mime_type().to_string(),
        None if looks_like_text(head, !whole || kept.len() > SNIFF_BYTES) => PLAIN_TEXT.to_string(),
        None => OCTET_STREAM.to_string(),
    };
    if whole && size <= capture_max {
        // `from_utf8` takes the buffer without copying; on failure the bytes
        // come back in the error and the file is not text after all.
        return match String::from_utf8(kept) {
            Ok(text) if !text.contains('\0') => {
                let capture = sniffed.starts_with("text/");
                (sniffed, Some(BodyText { text, capture }))
            }
            _ if sniffed.starts_with("text/") => (OCTET_STREAM.to_string(), None),
            _ => (sniffed, None),
        };
    }
    (sniffed, None)
}

/// Runs the secret scan over captured text on a blocking thread.
///
/// # Arguments
/// * `path` - the attachment's path, for the error.
/// * `text` - the captured text.
///
/// # Returns
/// The text, handed back.
///
/// # Errors
/// [`OkfError::SecretDetected`] for the first finding (the value is masked in
/// its message); [`OkfError::Refused`] if the scan thread was lost.
#[tracing::instrument(level = "debug", skip_all)]
async fn scan_text(path: &str, text: String) -> Result<String, OkfError> {
    let path = path.to_string();
    let (text, hits) = tokio::task::spawn_blocking(move || {
        let hits = scan_secrets(&path, &text);
        (text, hits)
    })
    .await
    .map_err(|_| OkfError::Refused {
        reason: "the secret scan was interrupted".to_string(),
    })?;
    match hits.into_iter().next() {
        None => Ok(text),
        Some(hit) => Err(OkfError::SecretDetected {
            path: hit.file,
            line: hit.line,
            rule: hit.rule,
            message: hit.message,
        }),
    }
}

/// The most attachment bytes a catalog may hold: its override
/// (`catalogs.attachment_quota`), else the server's default.
///
/// # Arguments
/// * `executor` - the account database (a pool or an open transaction).
/// * `catalog_id` - the catalog.
/// * `default` - `[attachments] default_catalog_quota`, in bytes.
///
/// # Returns
/// The quota in bytes.
///
/// # Errors
/// [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all)]
pub async fn catalog_quota<'e>(
    executor: impl sqlx::PgExecutor<'e>,
    catalog_id: i64,
    default: u64,
) -> Result<u64, OkfError> {
    let overridden: Option<Option<i64>> =
        sqlx::query_scalar("SELECT attachment_quota FROM catalogs WHERE id = $1")
            .bind(catalog_id)
            .fetch_optional(executor)
            .await?;
    Ok(overridden
        .flatten()
        .and_then(|bytes| u64::try_from(bytes).ok())
        .unwrap_or(default))
}

/// Refuses a file that would take the catalog's published bytes past its quota.
///
/// The check is `published bytes + size` against the catalog's override
/// (`catalogs.attachment_quota`) or `default_catalog_quota`; bytes whose digest
/// is already counted add nothing. Publish checks it again (Task 9): two
/// uploads may both pass here.
///
/// # Arguments
/// * `app` - the server.
/// * `db` - the catalog's store.
/// * `catalog_id` - the catalog.
/// * `sha256`, `size` - the file.
///
/// # Errors
/// [`OkfError::AttachmentQuotaExceeded`]; [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all)]
pub async fn check_quota(
    app: &App,
    db: &CatalogDb,
    catalog_id: i64,
    sha256: &Digest,
    size: u64,
) -> Result<(), OkfError> {
    let (used, counted): (i64, bool) = sqlx::query_as(
        "SELECT COALESCE(SUM(size), 0)::bigint, COALESCE(bool_or(sha256 = $2), false) \
         FROM attachment_blobs WHERE catalog_id = $1 AND published_at IS NOT NULL",
    )
    .bind(catalog_id)
    .bind(sha256.as_bytes().as_slice())
    .fetch_one(db.executor())
    .await?;
    if counted {
        return Ok(());
    }
    // Boxed: an inlined copy of this future overflows a debug test thread's stack.
    let quota = Box::pin(catalog_quota(
        app.accounts().executor(),
        catalog_id,
        app.config().attachments.default_catalog_quota.as_u64(),
    ))
    .await?;
    let used = u64::try_from(used).unwrap_or(0);
    if used.saturating_add(size) > quota {
        return Err(OkfError::AttachmentQuotaExceeded { used, quota });
    }
    Ok(())
}

/// Removes an abandoned upload: every version of its temporary copy, then its
/// intent row. Best effort: a failure is logged and the sweep (Task 9)
/// finishes the job.
///
/// # Arguments
/// * `db` - the catalog's store.
/// * `bucket` - the catalog's bucket.
/// * `intent` - the intent row's id.
#[tracing::instrument(level = "debug", skip_all)]
async fn discard(db: &CatalogDb, bucket: &BucketHandle, intent: Uuid) {
    let tmp = ObjectKey::tmp(&bucket.prefix, intent);
    if bucket.store.delete_all_versions(&tmp).await.is_err() {
        tracing::warn!("an abandoned upload's temporary copy could not be removed");
        return;
    }
    let deleted = sqlx::query("DELETE FROM attachment_uploads WHERE id = $1")
        .bind(intent)
        .execute(db.executor())
        .await;
    if deleted.is_err() {
        tracing::warn!("an abandoned upload's intent row could not be removed");
    }
}

/// P4 steps 1 and 2 and text capture: records the intent, streams the bytes to
/// `tmp/{id}`, and records the digest, text and sniffed type on the intent.
///
/// Runs outside any transaction. On any failure the temporary copy and the
/// intent are removed before the error is returned.
///
/// # Arguments
/// * `app` - the server.
/// * `catalog` - the catalog the file belongs to.
/// * `source` - where the bytes come from.
/// * `target` - the changeset and path the file is for.
///
/// # Returns
/// The prepared file.
///
/// # Errors
/// [`OkfError::AttachmentTooLarge`] past `max_file_size` or the source's cap;
/// [`OkfError::SecretDetected`] for text that holds a secret;
/// [`OkfError::AttachmentQuotaExceeded`]; [`OkfError::AttachmentsUnavailable`];
/// [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all, fields(catalog_id = catalog.id))]
pub async fn prepare(
    app: &App,
    catalog: &CatalogRow,
    source: Source,
    target: &Target<'_>,
) -> Result<Prepared, OkfError> {
    let config = &app.config().attachments;
    let (body, cap) = open_source(source, config.max_file_size.as_u64())?;
    let bucket = BucketHandle::open(app, catalog).await?;
    let db = app.store_db(&catalog.store).await?;
    let intent = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO attachment_uploads (id, catalog_id, changeset_id, created_at) \
         VALUES ($1, $2, $3, $4)",
    )
    .bind(intent)
    .bind(catalog.id)
    .bind(target.changeset_id)
    .bind(app.clock().now())
    .execute(db.executor())
    .await?;
    let prepared = stream_and_record(app, catalog, &bucket, &db, intent, body, cap, target).await;
    if prepared.is_err() {
        discard(&db, &bucket, intent).await;
    }
    prepared
}

/// The part of [`prepare`] that can fail after the intent row exists.
///
/// # Arguments
/// * `app`, `catalog` - as for [`prepare`].
/// * `bucket`, `db` - the catalog's bucket and store.
/// * `intent` - the intent row's id.
/// * `body`, `cap` - the opened source.
/// * `target` - the changeset and path.
///
/// # Returns
/// The prepared file.
///
/// # Errors
/// As [`prepare`].
// More than five parameters: they are one step's context, split off only to
// keep `prepare`'s cleanup in one place.
#[allow(clippy::too_many_arguments)]
#[tracing::instrument(level = "debug", skip_all)]
async fn stream_and_record(
    app: &App,
    catalog: &CatalogRow,
    bucket: &BucketHandle,
    db: &CatalogDb,
    intent: Uuid,
    body: BodyStream,
    cap: u64,
    target: &Target<'_>,
) -> Result<Prepared, OkfError> {
    let capture_max = app.config().attachments.text_capture_max.as_u64();
    let keep = usize::try_from(capture_max)
        .unwrap_or(usize::MAX)
        .max(SNIFF_BYTES);
    let kept = Arc::new(Mutex::new(Vec::new()));
    let body = tee(body, Arc::clone(&kept), keep);
    let key = ObjectKey::tmp(&bucket.prefix, intent);
    let (sha256, size) = bucket.map(bucket.store.put_stream(&key, body, cap).await)?;
    let kept = std::mem::take(&mut *kept.lock().unwrap_or_else(PoisonError::into_inner));
    let (media_type_sniffed, text) = classify(kept, size, capture_max);
    let text = match text {
        Some(body) => {
            let text = scan_text(target.path, body.text).await?;
            body.capture.then_some(text)
        }
        None => None,
    };
    // Early, so a refused upload fails before it is staged; `finalize` checks
    // again under the digest lock.
    purge_hold::check(db.executor(), catalog.id, &sha256, app.clock().now()).await?;
    check_quota(app, db, catalog.id, &sha256, size).await?;
    sqlx::query(
        "UPDATE attachment_uploads SET sha256 = $2, captured_text = $3, media_type_sniffed = $4 \
         WHERE id = $1",
    )
    .bind(intent)
    .bind(sha256.as_bytes().as_slice())
    .bind(text.as_deref())
    .bind(&media_type_sniffed)
    .execute(db.executor())
    .await?;
    Ok(Prepared {
        intent,
        sha256,
        size,
        has_text: text.is_some(),
        media_type_sniffed,
    })
}

/// What [`finalize`] needs besides the files.
#[derive(Debug, Clone, Copy)]
pub struct Finalizing<'a> {
    /// The catalog.
    pub catalog_id: i64,
    /// Its bucket.
    pub bucket: &'a BucketHandle,
    /// The server clock's now, for new blob rows.
    pub now: DateTime<Utc>,
    /// Set on a blob row when given; never cleared (import publishes at once).
    pub published_at: Option<DateTime<Utc>>,
}

/// SQLSTATE `program_limit_exceeded`: what PostgreSQL raises when a
/// `tsvector` would pass its size cap (about 1 MiB).
const PROGRAM_LIMIT_EXCEEDED: &str = "54000";

/// The fewest characters of captured text [`move_text`] keeps before it gives
/// up on search coverage and stores an empty text.
const TEXT_FLOOR_CHARS: i64 = 1024;

/// Moves one intent's captured text into `attachment_text`, inside the
/// database: the text never passes through this process.
///
/// The table's `tsv` column is generated from `text`, and a `tsvector` is
/// capped at about 1 MiB while it can be larger than its source (many
/// distinct words), so text within `text_capture_max` can still be refused.
/// Each attempt runs under a savepoint. On SQLSTATE 54000 the savepoint is
/// rolled back and the insert retried with a prefix half as long (cut by
/// `left()`, which counts characters, so never inside a UTF-8 sequence),
/// down to [`TEXT_FLOOR_CHARS`]; if even that fails, the text is stored
/// empty. The attachment is never refused over its search text, and search
/// covers the prefix that fit. `get_attachment` `inline` notices the stored
/// text is shorter than the file and refuses, pointing at the download.
///
/// # Arguments
/// * `conn` - the store transaction's connection.
/// * `intent` - the upload intent whose `captured_text` to move.
///
/// # Errors
/// [`OkfError::Database`], for any failure other than the size cap.
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "ingest.move_text"))]
pub(crate) async fn move_text<C>(conn: &mut C, intent: Uuid) -> Result<(), OkfError>
where
    C: Send,
    for<'c> &'c mut C: sqlx::PgExecutor<'c>,
{
    // `$2` is how many characters to keep; `i32::MAX` keeps them all.
    let mut keep = i64::from(i32::MAX);
    // One savepoint serves every attempt: `ROLLBACK TO` undoes the failed
    // insert but keeps the savepoint, so retrying inside it leaves nothing
    // open once the single `RELEASE` below runs.
    sqlx::query("SAVEPOINT attachment_text_insert")
        .execute(&mut *conn)
        .await?;
    loop {
        let inserted = sqlx::query(
            "INSERT INTO attachment_text (catalog_id, sha256, text) \
             SELECT catalog_id, sha256, left(captured_text, $2) FROM attachment_uploads \
             WHERE id = $1 AND captured_text IS NOT NULL \
             ON CONFLICT (catalog_id, sha256) DO NOTHING",
        )
        .bind(intent)
        .bind(i32::try_from(keep).unwrap_or(i32::MAX))
        .execute(&mut *conn)
        .await;
        match inserted {
            Ok(_) => {
                sqlx::query("RELEASE SAVEPOINT attachment_text_insert")
                    .execute(&mut *conn)
                    .await?;
                return Ok(());
            }
            Err(error)
                if keep > 0
                    && error
                        .as_database_error()
                        .and_then(|db_error| db_error.code())
                        .is_some_and(|code| code == PROGRAM_LIMIT_EXCEEDED) =>
            {
                sqlx::query("ROLLBACK TO SAVEPOINT attachment_text_insert")
                    .execute(&mut *conn)
                    .await?;
                let length: Option<i32> = sqlx::query_scalar(
                    "SELECT char_length(captured_text) FROM attachment_uploads WHERE id = $1",
                )
                .bind(intent)
                .fetch_optional(&mut *conn)
                .await?
                .flatten();
                let length = i64::from(length.unwrap_or(0)).min(keep);
                keep = if length / 2 >= TEXT_FLOOR_CHARS {
                    length / 2
                } else {
                    0
                };
                tracing::warn!(
                    kept_chars = keep,
                    "captured text exceeds PostgreSQL's tsvector limit; storing a prefix"
                );
            }
            Err(error) => return Err(error.into()),
        }
    }
}

/// P4 step 3's database and object work, on the caller's transaction.
///
/// Order: the catalog's `catalog_state` row `FOR KEY SHARE`, the digest locks
/// (sorted by key, P6), every intent `FOR UPDATE` (a missing intent refuses
/// the whole call before any object is written), then for each file: promote
/// `tmp/{id}` to the content key if absent, upsert the blob row (an existing
/// row keeps its incarnation), move the captured text and mark the intent
/// finalized.
///
/// # Arguments
/// * `conn` - the store transaction's connection (pass `&mut *tx`).
/// * `finalizing` - the catalog, bucket, clock and publication time.
/// * `prepared` - the files [`prepare`] returned.
///
/// # Returns
/// One [`Finalized`] per file, in order.
///
/// # Errors
/// [`OkfError::Refused`] when the catalog or an intent is gone;
/// [`OkfError::AttachmentsUnavailable`]; [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "ingest.finalize", catalog_id = finalizing.catalog_id))]
pub async fn finalize<C>(
    conn: &mut C,
    finalizing: &Finalizing<'_>,
    prepared: &[Prepared],
) -> Result<Vec<Finalized>, OkfError>
where
    C: Send,
    for<'c> &'c mut C: sqlx::PgExecutor<'c>,
{
    let Finalizing {
        catalog_id,
        bucket,
        now,
        published_at,
    } = *finalizing;
    let present: Option<i32> =
        sqlx::query_scalar("SELECT 1 FROM catalog_state WHERE id = $1 FOR KEY SHARE")
            .bind(catalog_id)
            .fetch_optional(&mut *conn)
            .await?;
    if present.is_none() {
        return Err(OkfError::Refused {
            reason: "the catalog no longer exists".to_string(),
        });
    }
    let digests: Vec<Digest> = prepared.iter().map(|file| file.sha256).collect();
    lock_digests(&mut *conn, catalog_id, &digests).await?;
    // Under the digest locks, so a purge cannot commit between this and the upsert.
    // Expired holds of these digests are deleted on the way: they name erased
    // content. Only rows whose digest lock this call holds, so it cannot wait
    // on a purge.
    purge_hold::prune_digests(&mut *conn, catalog_id, &digests, now).await?;
    for file in prepared {
        purge_hold::check(&mut *conn, catalog_id, &file.sha256, now).await?;
    }
    for file in prepared {
        let locked: Option<Uuid> = sqlx::query_scalar(
            "SELECT id FROM attachment_uploads \
             WHERE id = $1 AND catalog_id = $2 AND sha256 = $3 AND finalized_at IS NULL \
             FOR UPDATE",
        )
        .bind(file.intent)
        .bind(catalog_id)
        .bind(file.sha256.as_bytes().as_slice())
        .fetch_optional(&mut *conn)
        .await?;
        if locked.is_none() {
            return Err(OkfError::Refused {
                reason: "the upload was abandoned before it finished; attach the file again"
                    .to_string(),
            });
        }
    }
    let mut finalized = Vec::with_capacity(prepared.len());
    for file in prepared {
        let tmp = ObjectKey::tmp(&bucket.prefix, file.intent);
        let blob = ObjectKey::blob(&bucket.prefix, catalog_id, &file.sha256);
        bucket.map(bucket.store.promote(&tmp, &blob).await)?;
        let size = i64::try_from(file.size).map_err(|_| OkfError::AttachmentTooLarge {
            max: u64::try_from(i64::MAX).unwrap_or(u64::MAX),
        })?;
        // A new row gets `$6`; an existing one keeps its own incarnation and
        // only gains a publication time, never loses one.
        let incarnation: Uuid = sqlx::query_scalar(
            "INSERT INTO attachment_blobs \
                 (catalog_id, sha256, size, created_at, published_at, incarnation) \
             VALUES ($1, $2, $3, $4, $5, $6) \
             ON CONFLICT (catalog_id, sha256) DO UPDATE \
                 SET published_at = COALESCE(attachment_blobs.published_at, EXCLUDED.published_at) \
             RETURNING incarnation",
        )
        .bind(catalog_id)
        .bind(file.sha256.as_bytes().as_slice())
        .bind(size)
        .bind(now)
        .bind(published_at)
        .bind(Uuid::new_v4())
        .fetch_one(&mut *conn)
        .await?;
        move_text(&mut *conn, file.intent).await?;
        sqlx::query(
            "UPDATE attachment_uploads SET finalized_at = $2, captured_text = NULL WHERE id = $1",
        )
        .bind(file.intent)
        .bind(now)
        .execute(&mut *conn)
        .await?;
        finalized.push(Finalized {
            sha256: file.sha256,
            size: file.size,
            incarnation,
        });
    }
    Ok(finalized)
}

/// P4 step 4, after the caller's commit: deletes every version of each
/// temporary copy, then its finalized intent row. A failure is logged and
/// leaves the row, which housekeeping retries (Task 9).
///
/// # Arguments
/// * `db` - the catalog's store.
/// * `bucket` - the catalog's bucket.
/// * `prepared` - the files that were finalized.
#[tracing::instrument(level = "debug", skip_all)]
pub async fn cleanup_tmp(db: &CatalogDb, bucket: &BucketHandle, prepared: &[Prepared]) {
    for file in prepared {
        discard(db, bucket, file.intent).await;
    }
}

/// A fault a test injects into [`stage`]'s hook after the blob is upserted.
pub(crate) type Fault = Box<dyn FnOnce() -> Result<(), OkfError> + Send>;

/// Stages one attachment in a changeset: [`prepare`], then
/// [`apply_staged`] with a hook that runs [`finalize`] and an op that writes
/// the manifest with the returned incarnation, then [`cleanup_tmp`].
///
/// The manifest entry, the blob and text rows and the intent's finalization
/// commit in one transaction (plan decision P4).
///
/// # Arguments
/// * `ctx` - the call's context.
/// * `pinned` - the changeset, from [`ToolContext::changeset`].
/// * `path` - the attachment's path.
/// * `source` - the bytes.
/// * `declared_type` - the media type the caller declared; the manifest keeps
///   it, while text capture follows the sniffed type. `None` keeps the sniffed one.
/// * `by` - the call's `by`, if any.
///
/// # Returns
/// The staged attachment.
///
/// # Errors
/// As [`prepare`] and [`apply_staged`]; [`OkfError::Refused`] when the caller
/// has no user to record as the uploader or the catalog is not ready.
#[tracing::instrument(level = "debug", skip_all)]
pub async fn stage(
    ctx: &ToolContext,
    pinned: &Pinned,
    path: &AttachmentPath,
    source: Source,
    declared_type: Option<&str>,
    by: Option<&str>,
) -> Result<StagedAttachment, OkfError> {
    stage_with_fault(ctx, pinned, path, source, declared_type, by, None).await
}

/// [`stage`] with an optional fault, for the tests that prove the writes
/// commit together and for Task 9's races.
///
/// # Arguments
/// * `fault` - runs in the hook after the blob upsert; its error rolls the
///   write back.
/// * the rest - as [`stage`].
///
/// # Errors
/// As [`stage`], and the fault's.
// The arguments are `stage`'s plus the fault.
#[allow(clippy::too_many_arguments)]
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn stage_with_fault(
    ctx: &ToolContext,
    pinned: &Pinned,
    path: &AttachmentPath,
    source: Source,
    declared_type: Option<&str>,
    by: Option<&str>,
    fault: Option<Fault>,
) -> Result<StagedAttachment, OkfError> {
    let app = ctx.app();
    let uploaded_by = ctx
        .principal()
        .user_id
        .clone()
        .ok_or_else(|| OkfError::Refused {
            reason: "attachments are recorded against a user; this credential has none".to_string(),
        })?;
    let catalog = catalog_row(app, pinned.state.id()).await?;
    ensure_ready(app, &catalog).await?;
    let attachment_path = path.path();
    let target = Target {
        changeset_id: Some(pinned.row.id),
        path: &attachment_path,
    };
    // Boxed: these futures are large, and a test thread has a small stack.
    let prepared = Box::pin(prepare(app, &catalog, source, &target)).await?;
    let bucket = BucketHandle::open(app, &catalog).await?;
    let db = app.store_db(&catalog.store).await?;
    let media_type =
        declared_type.map_or_else(|| prepared.media_type_sniffed.clone(), str::to_string);

    let finalizing_bucket = bucket.clone();
    let finalizing_file = prepared.clone();
    let now = app.clock().now();
    let catalog_id = catalog.id;
    let hook: StoreHook<Finalized> = Box::new(move |tx: &mut StoreTx| {
        Box::pin(async move {
            let finalizing = Finalizing {
                catalog_id,
                bucket: &finalizing_bucket,
                now,
                published_at: None,
            };
            let mut done = finalize(&mut *tx, &finalizing, &[finalizing_file]).await?;
            if let Some(fault) = fault {
                fault()?;
            }
            done.pop().ok_or_else(|| OkfError::Refused {
                reason: "ingest finalized no file".to_string(),
            })
        })
    });
    let manifest_path = attachment_path.clone();
    let staged = Staged {
        hook: Some(hook),
        op: Box::new(move |finalized: Option<Finalized>| -> OpFn {
            Box::new(move |workspace, _context| {
                let finalized = finalized.ok_or_else(|| OkfError::Refused {
                    reason: "ingest produced no incarnation".to_string(),
                })?;
                let manifest = Manifest::Live {
                    incarnation: finalized.incarnation,
                    media_type,
                    sha256: finalized.sha256,
                    size: finalized.size,
                    uploaded_by,
                };
                // The manifest is JSON, so it is always UTF-8.
                let text =
                    String::from_utf8(manifest.to_bytes()?).map_err(|_| OkfError::Refused {
                        reason: "a manifest is not UTF-8".to_string(),
                    })?;
                workspace.write_atomic(&manifest_path, &text)?;
                Ok(OpOutcome {
                    touched: vec![manifest_path.clone()],
                    message: format!("{manifest_path}: attached"),
                    attachment_authority: AttachmentAuthority::Attachment,
                    ..OpOutcome::default()
                })
            })
        }),
    };
    let _report: WriteReport =
        Box::pin(apply_staged(ctx, &pinned.row.handle, by, None, staged)).await?;
    cleanup_tmp(&db, &bucket, std::slice::from_ref(&prepared)).await;
    Ok(StagedAttachment {
        path: attachment_path,
        sha256: prepared.sha256,
        size: prepared.size,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_is_utf8_without_nul() {
        assert!(looks_like_text("h\u{e9}llo".as_bytes(), false));
        assert!(!looks_like_text(b"a\0b", false));
        assert!(!looks_like_text(&[0xff, 0xfe, 0x41], false));
        // A character cut off by the end of a prefix is still text.
        let cut = &"\u{e9}".as_bytes()[..1];
        assert!(looks_like_text(cut, true));
        assert!(!looks_like_text(cut, false));
    }

    #[test]
    fn a_pem_block_is_scanned_though_it_sniffs_as_a_certificate() {
        let pem = format!("-----BEGIN {} PRIVATE KEY-----\nabc\n", "RSA");
        let (kind, text) = classify(pem.clone().into_bytes(), pem.len() as u64, 1024);
        // Magic bytes call a PEM block a certificate; it is still scanned.
        assert_eq!(kind, "application/x-x509-ca-cert");
        assert_eq!(text.as_ref().map(|body| body.capture), Some(false));
        assert_eq!(text.map(|body| body.text), Some(pem.clone()));
        assert_eq!(scan_secrets("k.txt", &pem).len(), 1);
    }

    #[test]
    fn classify_sniffs_by_content_and_captures_small_text() {
        let png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
        let (kind, text) = classify(png, 16, 1024);
        assert_eq!(kind, "image/png");
        assert_eq!(text, None);

        let (kind, text) = classify(b"hello\n".to_vec(), 6, 1024);
        assert_eq!(kind, "text/plain");
        assert_eq!(
            text,
            Some(BodyText {
                text: "hello\n".to_string(),
                capture: true
            })
        );

        // Over the capture limit: sniffed as text, not captured.
        let (kind, text) = classify(b"hello\n".to_vec(), 6, 4);
        assert_eq!(kind, "text/plain");
        assert_eq!(text, None);

        let (kind, text) = classify(vec![0, 1, 2, 3], 4, 1024);
        assert_eq!(kind, OCTET_STREAM);
        assert_eq!(text, None);
    }

    #[test]
    fn a_body_longer_than_what_was_kept_is_not_captured() {
        // `kept` holds 5 of 100 bytes: the text is sniffed, never captured.
        let (kind, text) = classify(b"hello".to_vec(), 100, 1000);
        assert_eq!(kind, "text/plain");
        assert_eq!(text, None);
    }
}
