//! The attachment sweep (plan Task 9, decisions P4, P5, P6 and P8): the
//! `prune_attachments` housekeeping task, and the removal of a deleted
//! catalog's objects.
//!
//! Three kinds of leftovers are reclaimed, each only by what the database
//! records, never by listing a bucket (except `tmp/`, by age):
//!
//! * **intents**: a finalized one only inventories its temporary copy and is
//!   retried every run; an unfinalized one older than 24 hours is a crashed or
//!   abandoned upload, whose `tmp/` object and (if a crash came after
//!   promotion) content object are removed;
//! * **unpublished blobs**: a blob row with no publication time, older than 24
//!   hours, that no open changeset's manifest names;
//! * **`tmp/` objects**, per bucket, by age (P8): crashed streams and
//!   incomplete multipart uploads.
//!
//! Every deletion of a content object runs in its own store transaction under
//! the digest lock (P6): it re-checks eligibility, deletes every object
//! version, deletes the rows and commits. A failed delete rolls back, so the
//! candidate is retried next run. A pass handles at most [`BATCH`] candidates
//! per kind, and a catalog whose candidate failed is skipped for the rest of
//! the pass, so one bucket's outage cannot starve the others. Two replicas
//! running a pass together are safe: each candidate is re-read under its
//! lock, so the loser finds nothing to do.

use std::collections::HashMap;
use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use sqlx::PgPool;
use uuid::Uuid;

use crate::app::App;
use crate::attachments::buckets::{BucketName, Buckets};
use crate::attachments::ingest::BucketHandle;
use crate::attachments::lock_digest;
use crate::attachments::manifest::Digest;
use crate::attachments::purge_hold;
use crate::attachments::store::ObjectKey;
use crate::error::OkfError;
use crate::stores::bounded::store_tx;
use crate::stores::CatalogDb;

/// How old an upload intent, an unpublished blob or a `tmp/` object must be
/// before the sweep removes it. Uploads last at most `transfer_timeout`
/// (5 minutes), so nothing live is that old (plan P8).
pub const STALE_AFTER_HOURS: i64 = 24;

/// The most candidates of each kind one pass handles, so a backlog never
/// holds a store's turn for long; the next run takes the rest.
pub const BATCH: i64 = 500;

/// How many digests catalog cleanup reads at a time (plan Task 9).
const CLEANUP_BATCH: i64 = 1000;

/// The open entries' manifest references, as a materialized CTE named `refs`
/// (`catalog_id`, hex `sha`). Only entries that must be manifests are cast
/// (plan P5): ready catalogs, flagged entries with content, direct-child
/// `.files/` paths. `CASE` keeps the cast from running on any other row even if
/// the planner reorders the joins, and `MATERIALIZED` keeps the filter from
/// being merged into the caller's query. `{scope}` is extra `AND` predicates
/// on the scan itself (a materialized CTE takes none from its caller): empty
/// for the whole store, a catalog and a digest for the per-candidate re-check.
#[cfg_attr(
    dylint_lib = "hyp_tracing",
    allow(uninstrumented_fn, reason = "builds a string")
)]
fn refs_cte(scope: &str) -> String {
    format!(
        r"WITH refs AS MATERIALIZED (
    SELECT c.catalog_id AS catalog_id,
           CASE WHEN s.attachments_ready_at IS NOT NULL
                     AND e.attachment_manifest
                     AND e.content IS NOT NULL
                     AND e.path ~ '^([^/]+/)*[^/]+\.files/[^/]+$'
                THEN convert_from(e.content, 'UTF8')::jsonb ->> 'sha256'
           END AS sha
    FROM changeset_entries e
    JOIN changesets c ON c.id = e.changeset_id AND c.state = 'open'
    JOIN catalog_state s ON s.id = c.catalog_id
    WHERE e.attachment_manifest AND e.content IS NOT NULL {scope}
)"
    )
}

/// What one store's pass removed, for the log line.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StoreSweep {
    /// Finalized intents whose temporary copy and row were removed.
    pub finalized_intents: u64,
    /// Stale unfinalized intents removed.
    pub stale_intents: u64,
    /// Unpublished, unreferenced blobs removed.
    pub blobs: u64,
    /// Expired purge-hold rows removed ([`super::purge_hold`]).
    pub purge_holds: u64,
}

/// The sweep's clock-derived cut-off: older than this is stale.
///
/// # Arguments
/// * `now` - the server clock.
///
/// # Returns
/// `now` minus [`STALE_AFTER_HOURS`].
#[cfg_attr(
    dylint_lib = "hyp_tracing",
    allow(uninstrumented_fn, reason = "arithmetic on a value")
)]
fn cutoff(now: DateTime<Utc>) -> DateTime<Utc> {
    now - TimeDelta::hours(STALE_AFTER_HOURS)
}

/// A catalog's bucket, looked up once per pass.
struct BucketLookup<'a> {
    accounts: &'a PgPool,
    buckets: &'a Buckets,
    cache: HashMap<i64, Option<BucketHandle>>,
}

impl<'a> BucketLookup<'a> {
    /// A lookup over the account database and the bucket registry.
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(uninstrumented_fn, reason = "builds a value")
    )]
    fn new(accounts: &'a PgPool, buckets: &'a Buckets) -> Self {
        Self {
            accounts,
            buckets,
            cache: HashMap::new(),
        }
    }

    /// The bucket `catalog_id` keeps its bytes in; `None` when the catalog
    /// has no registry row (its cleanup owns whatever is left).
    ///
    /// # Errors
    /// [`OkfError::AttachmentsUnavailable`] and [`OkfError::Busy`] as
    /// [`BucketHandle::open_named`]; [`OkfError::Database`].
    #[tracing::instrument(level = "debug", skip_all)]
    async fn of(&mut self, catalog_id: i64) -> Result<Option<BucketHandle>, OkfError> {
        if let Some(found) = self.cache.get(&catalog_id) {
            return Ok(found.clone());
        }
        let handle = bucket_of(self.accounts, self.buckets, catalog_id).await?;
        self.cache.insert(catalog_id, handle.clone());
        Ok(handle)
    }
}

/// The bucket a catalog's registry row names, opened.
///
/// # Arguments
/// * `accounts` - the account database.
/// * `buckets` - the bucket registry.
/// * `catalog_id` - the catalog; a deleted one still has its row until its
///   cleanup finishes (catalog stores P6).
///
/// # Returns
/// The handle, or `None` when there is no such row.
///
/// # Errors
/// As [`BucketHandle::open_named`]; [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all)]
pub async fn bucket_of(
    accounts: &PgPool,
    buckets: &Buckets,
    catalog_id: i64,
) -> Result<Option<BucketHandle>, OkfError> {
    let name: Option<String> = sqlx::query_scalar("SELECT bucket FROM catalogs WHERE id = $1")
        .bind(catalog_id)
        .fetch_optional(accounts)
        .await?;
    let Some(name) = name else {
        return Ok(None);
    };
    let name = BucketName::new(&name).map_err(|_| OkfError::Refused {
        reason: "a catalog names a malformed bucket".to_string(),
    })?;
    BucketHandle::open_named(buckets, &name).await.map(Some)
}

/// Deletes every version of the objects `keys` name, in one store
/// transaction's turn.
///
/// # Errors
/// [`OkfError::AttachmentsUnavailable`] when the bucket fails.
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn delete_objects(
    bucket: &BucketHandle,
    keys: &[ObjectKey],
) -> Result<(), OkfError> {
    for key in keys {
        bucket
            .store
            .delete_all_versions(key)
            .await
            .map_err(|error| error.into_okf(&bucket.name))?;
    }
    Ok(())
}

/// One pass over a store's attachment leftovers (the `prune_attachments`
/// store job).
///
/// Every kind is attempted even when an earlier candidate fails; the first
/// failure is returned after the pass, so the job is retried.
///
/// # Arguments
/// * `app` - the server (clock, account database, bucket registry).
/// * `db` - the store.
/// * `wait` - the database-side bound on each transaction's waits.
///
/// # Returns
/// What was removed.
///
/// # Errors
/// The first failure: [`OkfError::AttachmentsUnavailable`] for a bucket that
/// cannot be reached, [`OkfError::Database`], [`OkfError::StoreUnavailable`].
#[tracing::instrument(level = "debug", skip_all)]
pub async fn sweep_store(
    app: &App,
    db: &CatalogDb,
    wait: Duration,
) -> Result<StoreSweep, OkfError> {
    let stale = cutoff(app.clock().now());
    let mut buckets = BucketLookup::new(app.accounts().executor(), app.buckets());
    let mut report = StoreSweep::default();
    let mut first_failure: Option<OkfError> = None;
    let mut note = |what: &'static str, error: OkfError| {
        tracing::warn!(
            kind = error.kind(),
            "an attachment sweep step failed: {what}"
        );
        first_failure.get_or_insert(error);
    };

    match Box::pin(finalized_intents(db, &mut buckets, wait)).await {
        Ok((removed, failed)) => {
            report.finalized_intents = removed;
            if let Some(error) = failed {
                note("finalized intents", error);
            }
        }
        Err(error) => note("finalized intents", error),
    }
    match Box::pin(stale_intents(db, &mut buckets, stale, wait)).await {
        Ok((removed, failed)) => {
            report.stale_intents = removed;
            if let Some(error) = failed {
                note("stale intents", error);
            }
        }
        Err(error) => note("stale intents", error),
    }
    match Box::pin(unpublished_blobs(db, &mut buckets, stale, wait)).await {
        Ok((removed, failed)) => {
            report.blobs = removed;
            if let Some(error) = failed {
                note("unpublished blobs", error);
            }
        }
        Err(error) => note("unpublished blobs", error),
    }
    // Mandatory: a row names erased content and must not outlive its hold.
    match Box::pin(expired_purge_holds(app, db, wait)).await {
        Ok(removed) => report.purge_holds = removed,
        Err(error) => note("expired purge holds", error),
    }
    first_failure.map_or(Ok(report), Err)
}

/// Deletes the expired purge holds of a store in a transaction bounded by
/// `wait`, so a row another transaction holds fails the step instead of
/// hanging it.
///
/// # Returns
/// How many rows were deleted.
///
/// # Errors
/// [`OkfError::Database`], [`OkfError::StoreUnavailable`].
#[tracing::instrument(level = "debug", skip_all)]
async fn expired_purge_holds(app: &App, db: &CatalogDb, wait: Duration) -> Result<u64, OkfError> {
    let mut tx = store_tx(db, wait).await?;
    let removed = purge_hold::prune(&mut tx, app.clock().now()).await?;
    tx.commit().await?;
    Ok(removed)
}

/// A candidate of [`stale_intents`].
#[derive(sqlx::FromRow)]
struct StaleRow {
    id: Uuid,
    catalog_id: i64,
    sha256: Option<Vec<u8>>,
    created_at: DateTime<Utc>,
}

/// One pass's fairness bookkeeping for one kind of candidate.
///
/// A catalog whose candidate failed is skipped for the rest of the pass, and
/// the next page is read past it, so an unavailable bucket holding a full
/// batch of the oldest candidates cannot keep every other catalog's candidates
/// from being attempted. The skip lasts one pass: the next run tries the
/// catalog again.
#[derive(Default)]
struct Turn {
    /// Catalogs with a failure in this pass.
    failed: Vec<i64>,
    /// Candidates removed.
    removed: u64,
    /// Candidates that removed or failed (those that count against [`BATCH`]).
    attempts: i64,
    /// The first failure.
    failure: Option<OkfError>,
}

impl Turn {
    /// How many more candidates this pass may attempt.
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(uninstrumented_fn, reason = "arithmetic on a value")
    )]
    fn left(&self) -> i64 {
        BATCH - self.attempts
    }

    /// Whether `catalog_id` already failed in this pass.
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(uninstrumented_fn, reason = "a lookup in a short list")
    )]
    fn skips(&self, catalog_id: i64) -> bool {
        self.failed.contains(&catalog_id)
    }

    /// Records what became of one candidate of `catalog_id`.
    ///
    /// # Arguments
    /// * `catalog_id` - the candidate's catalog.
    /// * `outcome` - `Ok(true)` removed, `Ok(false)` nothing to do (not
    ///   counted against the batch), `Err` failed.
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(uninstrumented_fn, reason = "updates a counter")
    )]
    fn settle(&mut self, catalog_id: i64, outcome: Result<bool, OkfError>) {
        match outcome {
            Ok(true) => {
                self.removed += 1;
                self.attempts += 1;
            }
            Ok(false) => {}
            Err(error) => {
                self.attempts += 1;
                self.failed.push(catalog_id);
                self.failure.get_or_insert(error);
            }
        }
    }

    /// What the pass came to: how many were removed and the first failure.
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(uninstrumented_fn, reason = "moves a value")
    )]
    fn finish(self) -> (u64, Option<OkfError>) {
        (self.removed, self.failure)
    }
}

/// Finishes the finalized intents: deletes every version of each `tmp/{id}`,
/// then the row. Never touches the content key (P4).
///
/// # Returns
/// How many were removed, and the first failure of one that was not.
///
/// # Errors
/// [`OkfError::Database`] reading the candidates.
#[tracing::instrument(level = "debug", skip_all)]
async fn finalized_intents(
    db: &CatalogDb,
    buckets: &mut BucketLookup<'_>,
    wait: Duration,
) -> Result<(u64, Option<OkfError>), OkfError> {
    let mut turn = Turn::default();
    let mut cursor: Option<(DateTime<Utc>, Uuid)> = None;
    while turn.left() > 0 {
        let mut read = store_tx(db, wait).await?;
        let rows: Vec<(Uuid, i64, DateTime<Utc>)> = sqlx::query_as(
            "SELECT id, catalog_id, created_at FROM attachment_uploads \
             WHERE finalized_at IS NOT NULL AND catalog_id <> ALL($1) \
               AND ($2::timestamptz IS NULL OR (created_at, id) > ($2, $3)) \
             ORDER BY created_at, id LIMIT $4",
        )
        .bind(&turn.failed)
        .bind(cursor.map(|(at, _)| at))
        .bind(cursor.map(|(_, id)| id))
        .bind(turn.left())
        .fetch_all(&mut read)
        .await?;
        read.commit().await?;
        let exhausted = i64::try_from(rows.len()).unwrap_or(i64::MAX) < turn.left();
        for (intent, catalog_id, created_at) in rows {
            cursor = Some((created_at, intent));
            if turn.skips(catalog_id) {
                continue;
            }
            let outcome = async {
                let Some(bucket) = buckets.of(catalog_id).await? else {
                    return Ok(false);
                };
                delete_objects(&bucket, &[ObjectKey::tmp(&bucket.prefix, intent)]).await?;
                // Its own short bounded transaction, opened after the object
                // I/O: a row held by a concurrent cleanup fails this delete
                // within `wait` instead of occupying the connection.
                let mut tx = store_tx(db, wait).await?;
                let deleted = sqlx::query(
                    "DELETE FROM attachment_uploads WHERE id = $1 AND finalized_at IS NOT NULL",
                )
                .bind(intent)
                .execute(&mut tx)
                .await?;
                tx.commit().await?;
                Ok::<_, OkfError>(deleted.rows_affected() > 0)
            }
            .await;
            turn.settle(catalog_id, outcome);
        }
        if exhausted {
            break;
        }
    }
    Ok(turn.finish())
}

/// Removes the unfinalized intents older than `stale`, each under its digest
/// lock.
///
/// # Returns
/// How many were removed, and the first failure of one that was not.
///
/// # Errors
/// [`OkfError::Database`] reading the candidates.
#[tracing::instrument(level = "debug", skip_all)]
async fn stale_intents(
    db: &CatalogDb,
    buckets: &mut BucketLookup<'_>,
    stale: DateTime<Utc>,
    wait: Duration,
) -> Result<(u64, Option<OkfError>), OkfError> {
    let mut turn = Turn::default();
    let mut cursor: Option<(DateTime<Utc>, Uuid)> = None;
    while turn.left() > 0 {
        let mut read = store_tx(db, wait).await?;
        let rows: Vec<StaleRow> = sqlx::query_as(
            "SELECT id, catalog_id, sha256, created_at FROM attachment_uploads \
             WHERE finalized_at IS NULL AND created_at < $1 AND catalog_id <> ALL($2) \
               AND ($3::timestamptz IS NULL OR (created_at, id) > ($3, $4)) \
             ORDER BY created_at, id LIMIT $5",
        )
        .bind(stale)
        .bind(&turn.failed)
        .bind(cursor.map(|(at, _)| at))
        .bind(cursor.map(|(_, id)| id))
        .bind(turn.left())
        .fetch_all(&mut read)
        .await?;
        read.commit().await?;
        let exhausted = i64::try_from(rows.len()).unwrap_or(i64::MAX) < turn.left();
        for StaleRow {
            id: intent,
            catalog_id,
            sha256,
            created_at,
        } in rows
        {
            cursor = Some((created_at, intent));
            if turn.skips(catalog_id) {
                continue;
            }
            let outcome = async {
                let Some(bucket) = buckets.of(catalog_id).await? else {
                    return Ok(false);
                };
                Box::pin(remove_stale_intent(
                    db, &bucket, catalog_id, intent, sha256, stale, wait,
                ))
                .await
            }
            .await;
            turn.settle(catalog_id, outcome);
        }
        if exhausted {
            break;
        }
    }
    Ok(turn.finish())
}

/// A stored digest as the typed value, or `None` for a column that is not 32 bytes.
#[cfg_attr(
    dylint_lib = "hyp_tracing",
    allow(uninstrumented_fn, reason = "converts a value")
)]
fn digest_of(bytes: &[u8]) -> Option<Digest> {
    <[u8; 32]>::try_from(bytes).ok().map(Digest::from_bytes)
}

/// Removes one stale unfinalized intent in its own transaction (plan P4, P6).
///
/// Order: the digest lock (when the intent has recorded one), then the intent
/// row `FOR UPDATE` re-checked for staleness and for being unfinalized (a
/// finalize that won the lock leaves nothing to do). The `tmp/` copy goes; the
/// content object goes only when no blob row and no other unfinalized intent
/// of the catalog names the digest, so a young intent protects its digest and
/// a published blob keeps its bytes.
///
/// # Returns
/// `true` when the intent was removed, `false` when it was no longer stale.
///
/// # Errors
/// [`OkfError::AttachmentsUnavailable`] when the bucket fails (the
/// transaction rolls back and the intent is retried next run);
/// [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all, fields(catalog_id = catalog_id))]
async fn remove_stale_intent(
    db: &CatalogDb,
    bucket: &BucketHandle,
    catalog_id: i64,
    intent: Uuid,
    sha256: Option<Vec<u8>>,
    stale: DateTime<Utc>,
    wait: Duration,
) -> Result<bool, OkfError> {
    let digest = sha256.as_deref().and_then(digest_of);
    let mut tx = store_tx(db, wait).await?;
    if let Some(digest) = &digest {
        lock_digest(&mut tx, catalog_id, digest).await?;
    }
    let locked: Option<Uuid> = sqlx::query_scalar(
        "SELECT id FROM attachment_uploads \
         WHERE id = $1 AND finalized_at IS NULL AND created_at < $2 \
           AND sha256 IS NOT DISTINCT FROM $3 FOR UPDATE",
    )
    .bind(intent)
    .bind(stale)
    .bind(sha256.as_deref())
    .fetch_optional(&mut tx)
    .await?;
    if locked.is_none() {
        return Ok(false);
    }
    delete_objects(bucket, &[ObjectKey::tmp(&bucket.prefix, intent)]).await?;
    if let Some(digest) = &digest {
        let kept: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM attachment_blobs WHERE catalog_id = $1 AND sha256 = $2) \
                 OR EXISTS (SELECT 1 FROM attachment_uploads \
                            WHERE catalog_id = $1 AND sha256 = $2 AND id <> $3 \
                              AND finalized_at IS NULL)",
        )
        .bind(catalog_id)
        .bind(digest.as_bytes().as_slice())
        .bind(intent)
        .fetch_one(&mut tx)
        .await?;
        if !kept {
            let blob = ObjectKey::blob(&bucket.prefix, catalog_id, digest);
            delete_objects(bucket, &[blob]).await?;
        }
    }
    sqlx::query("DELETE FROM attachment_uploads WHERE id = $1")
        .bind(intent)
        .execute(&mut tx)
        .await?;
    tx.commit().await?;
    Ok(true)
}

/// Removes the unpublished blobs older than `stale` that no open changeset's
/// manifest names, each under its digest lock (plan P5).
///
/// # Returns
/// How many were removed, and the first failure of one that was not.
///
/// # Errors
/// [`OkfError::Database`] reading the candidates.
#[tracing::instrument(level = "debug", skip_all)]
async fn unpublished_blobs(
    db: &CatalogDb,
    buckets: &mut BucketLookup<'_>,
    stale: DateTime<Utc>,
    wait: Duration,
) -> Result<(u64, Option<OkfError>), OkfError> {
    let sql = format!(
        "{} SELECT b.catalog_id, b.sha256, b.created_at FROM attachment_blobs b \
         WHERE b.published_at IS NULL AND b.created_at < $1 AND b.catalog_id <> ALL($2) \
           AND ($3::timestamptz IS NULL OR (b.created_at, b.catalog_id, b.sha256) > ($3, $4, $5)) \
           AND NOT EXISTS (SELECT 1 FROM refs r \
                           WHERE r.catalog_id = b.catalog_id AND r.sha = encode(b.sha256, 'hex')) \
         ORDER BY b.created_at, b.catalog_id, b.sha256 LIMIT $6",
        refs_cte("")
    );
    let mut turn = Turn::default();
    let mut cursor: Option<(DateTime<Utc>, i64, Vec<u8>)> = None;
    while turn.left() > 0 {
        let mut read = store_tx(db, wait).await?;
        let rows: Vec<(i64, Vec<u8>, DateTime<Utc>)> =
            sqlx::query_as(sqlx::AssertSqlSafe(sql.clone()))
                .bind(stale)
                .bind(&turn.failed)
                .bind(cursor.as_ref().map(|(at, _, _)| *at))
                .bind(cursor.as_ref().map(|(_, catalog, _)| *catalog))
                .bind(cursor.as_ref().map(|(_, _, sha)| sha.clone()))
                .bind(turn.left())
                .fetch_all(&mut read)
                .await?;
        read.commit().await?;
        let exhausted = i64::try_from(rows.len()).unwrap_or(i64::MAX) < turn.left();
        for (catalog_id, sha256, created_at) in rows {
            cursor = Some((created_at, catalog_id, sha256.clone()));
            if turn.skips(catalog_id) {
                continue;
            }
            let outcome = async {
                let Some(digest) = digest_of(&sha256) else {
                    return Ok(false);
                };
                let Some(bucket) = buckets.of(catalog_id).await? else {
                    return Ok(false);
                };
                Box::pin(remove_unpublished_blob(
                    db, &bucket, catalog_id, &digest, stale, wait,
                ))
                .await
            }
            .await;
            turn.settle(catalog_id, outcome);
        }
        if exhausted {
            break;
        }
    }
    Ok(turn.finish())
}

/// Removes one unpublished blob in its own transaction: the digest lock, then
/// the same eligibility re-checked (still unpublished, still old, still named
/// by no open manifest), then every version of the object, then the row (its
/// text cascades).
///
/// # Returns
/// `true` when the blob was removed, `false` when it was no longer eligible.
///
/// # Errors
/// [`OkfError::AttachmentsUnavailable`] when the bucket fails (the
/// transaction rolls back); [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all, fields(catalog_id = catalog_id))]
pub(crate) async fn remove_unpublished_blob(
    db: &CatalogDb,
    bucket: &BucketHandle,
    catalog_id: i64,
    digest: &Digest,
    stale: DateTime<Utc>,
    wait: Duration,
) -> Result<bool, OkfError> {
    let mut tx = store_tx(db, wait).await?;
    lock_digest(&mut tx, catalog_id, digest).await?;
    let sql = format!(
        "{} SELECT b.sha256 FROM attachment_blobs b \
         WHERE b.catalog_id = $1 AND b.sha256 = $2 AND b.published_at IS NULL \
           AND b.created_at < $3 \
           AND NOT EXISTS (SELECT 1 FROM refs r \
                           WHERE r.catalog_id = b.catalog_id AND r.sha = encode(b.sha256, 'hex')) \
         FOR UPDATE OF b",
        // The scan reads this catalog's flagged entries that mention this
        // digest (a byte search: no decoding, so no cast to fail), not the
        // whole store's.
        refs_cte("AND c.catalog_id = $1 AND position(convert_to($4, 'UTF8') IN e.content) > 0")
    );
    let eligible: Option<Vec<u8>> = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(catalog_id)
        .bind(digest.as_bytes().as_slice())
        .bind(stale)
        .bind(digest.to_string())
        .fetch_optional(&mut tx)
        .await?;
    if eligible.is_none() {
        return Ok(false);
    }
    let blob = ObjectKey::blob(&bucket.prefix, catalog_id, digest);
    delete_objects(bucket, &[blob]).await?;
    sqlx::query("DELETE FROM attachment_blobs WHERE catalog_id = $1 AND sha256 = $2")
        .bind(catalog_id)
        .bind(digest.as_bytes().as_slice())
        .execute(&mut tx)
        .await?;
    tx.commit().await?;
    Ok(true)
}

/// Sweeps every bucket's `tmp/` prefix by age (the `prune_attachments`
/// cluster job, plan P8): object versions, delete markers and incomplete
/// multipart uploads started more than [`STALE_AFTER_HOURS`] ago. This covers a
/// failed step 4 of an upload, a crash mid-stream and the `tmp/` objects of a
/// catalog deleted mid-upload, with no intent row or upload id recorded.
///
/// Every bucket is attempted; the first failure is returned afterwards.
///
/// # Arguments
/// * `app` - the server (clock, account database, bucket registry).
///
/// # Returns
/// `(versions deleted, uploads aborted)`, summed over the buckets.
///
/// # Errors
/// The first bucket failure ([`OkfError::AttachmentsUnavailable`]);
/// [`OkfError::Database`] reading the registry.
#[tracing::instrument(level = "debug", skip_all)]
pub async fn sweep_buckets(app: &App) -> Result<(u64, u64), OkfError> {
    let stale = cutoff(app.clock().now());
    let names: Vec<String> = sqlx::query_scalar("SELECT name FROM buckets ORDER BY name")
        .fetch_all(app.accounts().executor())
        .await?;
    let mut totals = (0_u64, 0_u64);
    let mut first_failure: Option<OkfError> = None;
    for name in names {
        let outcome = async {
            let name = BucketName::new(&name).map_err(|_| OkfError::Refused {
                reason: "a bucket row has a malformed name".to_string(),
            })?;
            let store = app.buckets().get(&name).await?;
            store
                .sweep_tmp(stale)
                .await
                .map_err(|error| error.into_okf(&name))
        }
        .await;
        match outcome {
            Ok(swept) => {
                totals.0 += swept.versions_deleted;
                totals.1 += swept.uploads_aborted;
            }
            Err(error) => {
                tracing::warn!(kind = error.kind(), "sweeping a bucket's tmp prefix failed");
                first_failure.get_or_insert(error);
            }
        }
    }
    first_failure.map_or(Ok(totals), Err)
}

/// Deletes every object a deleted catalog's inventory names, and the
/// inventory rows (steps 1 and 2 of plan Task 9's catalog cleanup).
///
/// Works in batches of 1000 digests, each digest in its own store transaction
/// under its lock (P6): every version of the content object, of each intent's
/// `tmp/{id}` and (when the intent recorded one) of its content key, then the
/// `attachment_uploads` and `attachment_blobs` rows. Intents with no digest
/// yet only have a `tmp/` object. Safe to repeat and to resume: rows go only
/// after their objects, so an interrupted run's inventory still names what is
/// left.
///
/// # Arguments
/// * `db` - the catalog's store.
/// * `bucket` - the catalog's bucket (from its registry row).
/// * `catalog_id` - the deleted catalog.
/// * `wait` - the database-side bound on each transaction's waits.
///
/// # Errors
/// [`OkfError::AttachmentsUnavailable`] when the bucket fails;
/// [`OkfError::StoreUnavailable`]; [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all, fields(catalog_id = catalog_id))]
pub async fn remove_catalog_objects(
    db: &CatalogDb,
    bucket: &BucketHandle,
    catalog_id: i64,
    wait: Duration,
) -> Result<(), OkfError> {
    loop {
        let mut read = store_tx(db, wait).await?;
        let digests: Vec<Vec<u8>> = sqlx::query_scalar(
            "SELECT sha256 FROM attachment_blobs WHERE catalog_id = $1 \
             UNION SELECT sha256 FROM attachment_uploads \
                   WHERE catalog_id = $1 AND sha256 IS NOT NULL \
             LIMIT $2",
        )
        .bind(catalog_id)
        .bind(CLEANUP_BATCH)
        .fetch_all(&mut read)
        .await?;
        let undigested: Vec<Uuid> = sqlx::query_scalar(
            "SELECT id FROM attachment_uploads WHERE catalog_id = $1 AND sha256 IS NULL LIMIT $2",
        )
        .bind(catalog_id)
        .bind(CLEANUP_BATCH)
        .fetch_all(&mut read)
        .await?;
        read.commit().await?;
        if digests.is_empty() && undigested.is_empty() {
            return Ok(());
        }
        for bytes in digests {
            let Some(digest) = digest_of(&bytes) else {
                // Not a SHA-256: it names no object, only a row to drop.
                let mut tx = store_tx(db, wait).await?;
                sqlx::query("DELETE FROM attachment_uploads WHERE catalog_id = $1 AND sha256 = $2")
                    .bind(catalog_id)
                    .bind(&bytes)
                    .execute(&mut tx)
                    .await?;
                tx.commit().await?;
                continue;
            };
            Box::pin(remove_digest(db, bucket, catalog_id, &digest, wait)).await?;
        }
        for intent in undigested {
            delete_objects(bucket, &[ObjectKey::tmp(&bucket.prefix, intent)]).await?;
            let mut tx = store_tx(db, wait).await?;
            sqlx::query("DELETE FROM attachment_uploads WHERE id = $1 AND sha256 IS NULL")
                .bind(intent)
                .execute(&mut tx)
                .await?;
            tx.commit().await?;
        }
    }
}

/// Removes everything one digest names in a deleted catalog, in one store
/// transaction under the digest lock: each intent's temporary copy, the
/// content object, then the intent and blob rows.
///
/// # Errors
/// As [`remove_catalog_objects`].
#[tracing::instrument(level = "debug", skip_all, fields(catalog_id = catalog_id))]
async fn remove_digest(
    db: &CatalogDb,
    bucket: &BucketHandle,
    catalog_id: i64,
    digest: &Digest,
    wait: Duration,
) -> Result<(), OkfError> {
    let mut tx = store_tx(db, wait).await?;
    lock_digest(&mut tx, catalog_id, digest).await?;
    let intents: Vec<Uuid> = sqlx::query_scalar(
        "SELECT id FROM attachment_uploads WHERE catalog_id = $1 AND sha256 = $2 FOR UPDATE",
    )
    .bind(catalog_id)
    .bind(digest.as_bytes().as_slice())
    .fetch_all(&mut tx)
    .await?;
    let mut keys: Vec<ObjectKey> = intents
        .iter()
        .map(|intent| ObjectKey::tmp(&bucket.prefix, *intent))
        .collect();
    keys.push(ObjectKey::blob(&bucket.prefix, catalog_id, digest));
    delete_objects(bucket, &keys).await?;
    sqlx::query("DELETE FROM attachment_uploads WHERE catalog_id = $1 AND sha256 = $2")
        .bind(catalog_id)
        .bind(digest.as_bytes().as_slice())
        .execute(&mut tx)
        .await?;
    sqlx::query("DELETE FROM attachment_blobs WHERE catalog_id = $1 AND sha256 = $2")
        .bind(catalog_id)
        .bind(digest.as_bytes().as_slice())
        .execute(&mut tx)
        .await?;
    tx.commit().await?;
    Ok(())
}
