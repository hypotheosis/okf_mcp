//! The re-upload hold after a purge (issue #1504).
//!
//! A presigned download URL names the blob's content-addressed key and is
//! redeemed by the bucket, which does not ask this server. A URL issued before
//! a purge therefore stays valid until it expires ([`DOWNLOAD_LIFETIME`]), and
//! would fetch the same bytes if they were uploaded again under the same key
//! in that time. So a purge records its digest here, and ingest refuses that
//! digest in that catalog until [`PURGE_REUPLOAD_HOLD`] has passed.
//!
//! The hold covers a URL signed after the purge's commit too: a download signs
//! as of a clock reading taken before it read the blob row, and it signs only
//! if that read found the row, so that reading precedes the commit and the URL
//! expires by the commit plus [`DOWNLOAD_LIFETIME`] (`download_url` in
//! `mcp::attachments`).
//!
//! Every function takes `now` from the caller, who reads it from the server
//! clock ([`crate::clock::Clock`]), so the write and the check use one clock
//! source and a test can move it. The digest names erased content, so a row
//! lives only for the hold: ingest's `finalize` deletes the expired rows of the
//! digests it holds locks for, and `prune` (run by `prune_attachments`) deletes
//! the rest.

use std::time::Duration;

use chrono::{DateTime, SecondsFormat, Utc};

use super::manifest::Digest;
use super::token::DOWNLOAD_LIFETIME;
use crate::error::OkfError;

/// Slack added to [`DOWNLOAD_LIFETIME`] for the clocks of the replicas and of
/// the bucket, which may disagree by up to this much.
pub const PURGE_REUPLOAD_SKEW: Duration = Duration::from_secs(60);

/// How long after a purge the same digest may not be uploaded again to the
/// same catalog: the longest a URL signed before the purge can live, plus
/// [`PURGE_REUPLOAD_SKEW`].
pub const PURGE_REUPLOAD_HOLD: Duration = DOWNLOAD_LIFETIME.saturating_add(PURGE_REUPLOAD_SKEW);

/// The instant before which a purge is old enough to be forgotten.
#[cfg_attr(
    dylint_lib = "hyp_tracing",
    allow(uninstrumented_fn, reason = "pure arithmetic on a value")
)]
fn cutoff(now: DateTime<Utc>) -> DateTime<Utc> {
    now - chrono::Duration::from_std(PURGE_REUPLOAD_HOLD).unwrap_or_default()
}

/// Records that `digest` was purged from the catalog at `now`.
///
/// This is one upsert and nothing else, so the caller can take `now` right
/// before it and commit right after (see the purge). It cannot wait on a
/// writer of its own row: every other writer of a digest's row holds that
/// digest's lock (a purge, [`prune_digests`] in ingest), and the caller holds
/// it. The one writer that does not is the housekeeping [`prune`], which
/// deletes an expired row in a short transaction bounded by the database wait,
/// so the upsert can queue behind it only that long, well inside the skew
/// margin.
///
/// # Arguments
/// * `conn` - the purge's store transaction, under the digest lock.
/// * `catalog_id` - the catalog.
/// * `digest` - the purged content's SHA-256.
/// * `now` - the server clock's now.
///
/// # Errors
/// [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "purge_hold.record", catalog_id = catalog_id))]
pub(crate) async fn record<C>(
    conn: &mut C,
    catalog_id: i64,
    digest: &Digest,
    now: DateTime<Utc>,
) -> Result<(), OkfError>
where
    C: Send,
    for<'c> &'c mut C: sqlx::PgExecutor<'c>,
{
    sqlx::query(
        "INSERT INTO attachment_purged_digests (catalog_id, sha256, purged_at) \
         VALUES ($1, $2, $3) \
         ON CONFLICT (catalog_id, sha256) DO UPDATE SET purged_at = EXCLUDED.purged_at",
    )
    .bind(catalog_id)
    .bind(digest.as_bytes().as_slice())
    .bind(now)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Refuses `digest` when it was purged from the catalog within the hold.
///
/// # Arguments
/// * `conn` - a store connection or pool; [`super::ingest::finalize`] passes its
///   transaction, under the digest lock, which makes the answer final.
/// * `catalog_id` - the catalog.
/// * `digest` - the content's SHA-256.
/// * `now` - the server clock's now.
///
/// # Errors
/// [`OkfError::Refused`] while the hold lasts, saying when to try again;
/// [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "purge_hold.check", catalog_id = catalog_id))]
pub(crate) async fn check<'e, E>(
    conn: E,
    catalog_id: i64,
    digest: &Digest,
    now: DateTime<Utc>,
) -> Result<(), OkfError>
where
    E: sqlx::PgExecutor<'e>,
{
    let held_until: Option<DateTime<Utc>> = sqlx::query_scalar(
        "SELECT purged_at FROM attachment_purged_digests \
         WHERE catalog_id = $1 AND sha256 = $2 AND purged_at > $3",
    )
    .bind(catalog_id)
    .bind(digest.as_bytes().as_slice())
    .bind(cutoff(now))
    .fetch_optional(conn)
    .await?
    .map(|purged_at: DateTime<Utc>| {
        purged_at + chrono::Duration::from_std(PURGE_REUPLOAD_HOLD).unwrap_or_default()
    });
    match held_until {
        Some(until) => Err(OkfError::Refused {
            reason: format!(
                "this content was purged recently; try again after {}",
                until.to_rfc3339_opts(SecondsFormat::Secs, true)
            ),
        }),
        None => Ok(()),
    }
}

/// Deletes the expired rows of `digests` in a catalog.
///
/// Called by ingest under the digests' locks, so no purge writes these rows
/// meanwhile and nothing here waits on one; it never touches another digest's
/// row, so a purge of another digest is not blocked either.
///
/// # Arguments
/// * `conn` - the ingest transaction's connection, after the digest locks.
/// * `catalog_id` - the catalog.
/// * `digests` - the digests the caller holds locks for.
/// * `now` - the server clock's now.
///
/// # Errors
/// [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "purge_hold.prune_digests", catalog_id = catalog_id))]
pub(crate) async fn prune_digests<C>(
    conn: &mut C,
    catalog_id: i64,
    digests: &[Digest],
    now: DateTime<Utc>,
) -> Result<(), OkfError>
where
    C: Send,
    for<'c> &'c mut C: sqlx::PgExecutor<'c>,
{
    let keys: Vec<&[u8]> = digests
        .iter()
        .map(|digest| digest.as_bytes().as_slice())
        .collect();
    sqlx::query(
        "DELETE FROM attachment_purged_digests \
         WHERE catalog_id = $1 AND sha256 = ANY($2) AND purged_at < $3",
    )
    .bind(catalog_id)
    .bind(keys)
    .bind(cutoff(now))
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Deletes every expired row of a store.
///
/// The housekeeping sweep runs it in a transaction bounded by the database
/// wait ([`crate::stores::bounded::store_tx`]), so a row another transaction
/// holds fails the step instead of hanging it.
///
/// # Arguments
/// * `conn` - a store connection.
/// * `now` - the server clock's now.
///
/// # Returns
/// How many rows were deleted.
///
/// # Errors
/// [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "purge_hold.prune"))]
pub(crate) async fn prune<'e, E>(conn: E, now: DateTime<Utc>) -> Result<u64, OkfError>
where
    E: sqlx::PgExecutor<'e>,
{
    Ok(
        sqlx::query("DELETE FROM attachment_purged_digests WHERE purged_at < $1")
            .bind(cutoff(now))
            .execute(conn)
            .await?
            .rows_affected(),
    )
}
