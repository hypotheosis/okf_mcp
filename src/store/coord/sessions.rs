//! Coordination identities: who is present in a catalog (plan decision P2,
//! as corrected by issue #1618).
//!
//! An identity ("session" in the tools) is a user, a credential and a key.
//! The credential is the digest of the API key or OAuth grant
//! ([`crate::coord::session::credential_digest`]); the key is `''` for the
//! credential's default identity, or the caller's explicit `session`
//! argument. So reconnecting on the same credential keeps the same identity
//! and id. The row also records `transport`, the connection key that last
//! used it, so that an ordinary tool call such as `search`, which carries no
//! `session` argument, still finds the identity its connection named last.
//!
//! An identity lasts until its credential is revoked, expires or is deleted,
//! or until it has made no coordination call for `[coordination]
//! identity_idle_expiry` (housekeeping's [`prune`] and
//! [`delete_credentials`]). Rows written before migration 0022 have no
//! credential, are never matched again, and age out.

use chrono::{DateTime, Utc};
use sqlx::PgExecutor;

use crate::coord::session::Caller;
use crate::error::OkfError;
use crate::store::changesets;
use crate::stores::CatalogDb;

/// The label a session gets when its first call names none.
pub const DEFAULT_LABEL: &str = "agent";

/// The most sessions [`live`] returns, newest first. A catalog with more
/// live sessions than this shows the most recently seen.
pub const LIVE_MAX: i64 = 500;

/// A session as `who` shows it.
// `sqlx::FromRow` reads a row by column name (as a Python ORM would map a
// row to an object).
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct SessionRow {
    /// The session id, which mentions target.
    pub id: i64,
    /// The owner's user id.
    pub user_id: String,
    /// The label the agent gave itself.
    pub label: String,
    /// What the agent says it is doing.
    pub status: String,
    /// When the session last made a coordination call.
    pub last_seen: DateTime<Utc>,
}

/// The key of the credential's default identity in `session_key`. An
/// explicit `session` argument is never empty, so the two never collide.
pub const DEFAULT_KEY: &str = "";

/// Finds the caller's identity, without creating one.
///
/// * With an explicit `session` argument: the row of the caller's credential
///   keyed by it, and nothing else (a missing row is a missing identity,
///   never a fall-back).
/// * Else, the row of the caller's credential bound to this connection
///   (`transport`), so a connection that named a `session` keeps it.
/// * Else, the credential's default identity.
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "coord.sessions.resolve"))]
pub(super) async fn resolve<C>(
    conn: &mut C,
    catalog_id: i64,
    caller: &Caller,
) -> Result<Option<i64>, OkfError>
where
    C: Send,
    for<'c> &'c mut C: PgExecutor<'c>,
{
    // `&mut *conn` re-borrows the connection so it can be used again below
    // (a Rust `&mut` is moved by a call unless re-borrowed).
    if let Some(key) = &caller.explicit {
        return Ok(sqlx::query_scalar(
            "SELECT id FROM coord_sessions \
             WHERE catalog_id = $1 AND user_id = $2 AND credential = $3 AND session_key = $4",
        )
        .bind(catalog_id)
        .bind(&caller.user_id)
        .bind(&caller.credential)
        .bind(key)
        .fetch_optional(&mut *conn)
        .await?);
    }
    // The bound row sorts first (`true` before `false`; a NULL `transport`
    // comparison sorts last); the unique indexes keep each branch to at
    // most one row.
    Ok(sqlx::query_scalar(
        "SELECT id FROM coord_sessions \
         WHERE catalog_id = $1 AND user_id = $2 AND credential = $3 \
           AND (transport = $4 OR session_key = $5) \
         ORDER BY (transport = $4) DESC NULLS LAST LIMIT 1",
    )
    .bind(catalog_id)
    .bind(&caller.user_id)
    .bind(&caller.credential)
    .bind(&caller.transport)
    .bind(DEFAULT_KEY)
    .fetch_optional(&mut *conn)
    .await?)
}

/// The caller's session id, if it has one. Never creates a row.
///
/// # Arguments
/// * `db` - the catalog's store.
/// * `catalog_id` - the catalog.
/// * `caller` - who is calling ([`crate::coord::session::caller`]).
///
/// # Returns
/// The session id, or `None` when no row matches (`resolve`'s order).
///
/// # Errors
/// [`OkfError::StoreUnavailable`] or [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "coord.sessions.find"))]
pub async fn find(
    db: &CatalogDb,
    catalog_id: i64,
    caller: &Caller,
) -> Result<Option<i64>, OkfError> {
    let mut conn = db.acquire().await?;
    resolve(&mut conn, catalog_id, caller).await
}

/// Creates or refreshes the caller's identity, and binds the connection to it.
///
/// Every coordination tool calls this first, which is how presence stays
/// fresh. It resolves the identity in `resolve`'s order. A missing one is
/// inserted under the caller's credential, keyed by the explicit `session`
/// argument, else [`DEFAULT_KEY`], with the label defaulting to the caller's
/// `default_label` (an OAuth client's name), else [`DEFAULT_LABEL`]. An
/// existing one gets a new `last_seen`, and a new `label` or `status` when
/// given (an empty `status` clears it). When the caller has a connection key,
/// `transport` moves to this row and is cleared from the user's other rows in
/// the catalog, in the same transaction.
///
/// The user's touches in a catalog are serialised by an advisory lock, so
/// two calls on one connection that name different sessions cannot both
/// claim the transport (the partial unique index would refuse the second).
///
/// # Arguments
/// * `conn` - a store **transaction** (pass `&mut tx`); the catalog lock and
///   the advisory lock last until it ends.
/// * `catalog_id` - the catalog.
/// * `caller` - who is calling.
/// * `label` - a new label, already checked by the caller.
/// * `status` - a new status, already checked by the caller.
/// * `now` - the server clock.
///
/// # Returns
/// The session id.
///
/// # Errors
/// [`OkfError::Refused`] when the catalog is gone; [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "coord.sessions.touch"))]
pub async fn touch<C>(
    conn: &mut C,
    catalog_id: i64,
    caller: &Caller,
    label: Option<&str>,
    status: Option<&str>,
    now: DateTime<Utc>,
) -> Result<i64, OkfError>
where
    C: Send,
    for<'c> &'c mut C: PgExecutor<'c>,
{
    let key = caller.explicit.as_deref().unwrap_or(DEFAULT_KEY);
    changesets::lock_catalog(conn, catalog_id).await?;
    sqlx::query(
        "SELECT pg_advisory_xact_lock(\
             hashtextextended('okf.coord_sessions:' || $1::text || ':' || $2, 0))",
    )
    .bind(catalog_id)
    .bind(&caller.user_id)
    .execute(&mut *conn)
    .await?;

    // The row may be deleted by `prune` between the lookup and the update
    // (it takes no catalog lock): then the update finds nothing, and the
    // identity is created again below.
    let mut id = None;
    if let Some(found) = resolve(conn, catalog_id, caller).await? {
        release_transport(conn, catalog_id, caller, Some(found)).await?;
        id = sqlx::query_scalar(
            "UPDATE coord_sessions \
             SET last_seen = GREATEST(last_seen, $2), label = COALESCE($3, label), \
                 status = COALESCE($4, status), transport = COALESCE($5, transport) \
             WHERE id = $1 RETURNING id",
        )
        .bind(found)
        .bind(now)
        .bind(label)
        .bind(status)
        .bind(&caller.transport)
        .fetch_optional(&mut *conn)
        .await?;
    }
    if let Some(id) = id {
        return Ok(id);
    }
    release_transport(conn, catalog_id, caller, None).await?;
    let label = label
        .or(caller.default_label.as_deref())
        .unwrap_or(DEFAULT_LABEL);
    Ok(sqlx::query_scalar(
        "INSERT INTO coord_sessions \
             (catalog_id, user_id, credential, session_key, transport, label, status, last_seen) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8) RETURNING id",
    )
    .bind(catalog_id)
    .bind(&caller.user_id)
    .bind(&caller.credential)
    .bind(key)
    .bind(&caller.transport)
    .bind(label)
    .bind(status.unwrap_or(""))
    .bind(now)
    .fetch_one(&mut *conn)
    .await?)
}

/// Clears the caller's connection from every other session row of the user
/// in the catalog (all rows when `keep` is `None`).
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "coord.sessions.release_transport"))]
async fn release_transport<C>(
    conn: &mut C,
    catalog_id: i64,
    caller: &Caller,
    keep: Option<i64>,
) -> Result<(), OkfError>
where
    C: Send,
    for<'c> &'c mut C: PgExecutor<'c>,
{
    let Some(digest) = &caller.transport else {
        return Ok(());
    };
    sqlx::query(
        "UPDATE coord_sessions SET transport = NULL \
         WHERE catalog_id = $1 AND user_id = $2 AND transport = $3 \
           AND ($4::bigint IS NULL OR id <> $4)",
    )
    .bind(catalog_id)
    .bind(&caller.user_id)
    .bind(digest)
    .bind(keep)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// The sessions seen since `since`, newest first, at most [`LIVE_MAX`].
///
/// # Arguments
/// * `db` - the catalog's store.
/// * `catalog_id` - the catalog.
/// * `since` - the cutoff: sessions with `last_seen` before it are left out.
/// * `room_id` - when given, only sessions of users who are members of this
///   room of the catalog.
///
/// # Returns
/// The matching sessions.
///
/// # Errors
/// [`OkfError::StoreUnavailable`] or [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "coord.sessions.live"))]
pub async fn live(
    db: &CatalogDb,
    catalog_id: i64,
    since: DateTime<Utc>,
    room_id: Option<i64>,
) -> Result<Vec<SessionRow>, OkfError> {
    Ok(sqlx::query_as(
        "SELECT id, user_id, label, status, last_seen FROM coord_sessions \
         WHERE catalog_id = $1 AND last_seen >= $2 \
           AND ($3::bigint IS NULL OR user_id IN ( \
                SELECT m.user_id FROM coord_members m \
                JOIN coord_rooms r ON r.id = m.room_id \
                WHERE m.room_id = $3 AND r.catalog_id = $1)) \
         ORDER BY last_seen DESC, id LIMIT $4",
    )
    .bind(catalog_id)
    .bind(since)
    .bind(room_id)
    .bind(LIVE_MAX)
    .fetch_all(db.executor())
    .await?)
}

/// One session of the catalog by id.
///
/// # Arguments
/// * `db` - the catalog's store.
/// * `catalog_id` - the catalog.
/// * `id` - the session id.
///
/// # Returns
/// The session, or `None` if there is none in this catalog. The caller
/// decides from `last_seen` whether it is live.
///
/// # Errors
/// [`OkfError::StoreUnavailable`] or [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "coord.sessions.by_id"))]
pub async fn by_id(
    db: &CatalogDb,
    catalog_id: i64,
    id: i64,
) -> Result<Option<SessionRow>, OkfError> {
    Ok(sqlx::query_as(
        "SELECT id, user_id, label, status, last_seen FROM coord_sessions \
         WHERE catalog_id = $1 AND id = $2",
    )
    .bind(catalog_id)
    .bind(id)
    .fetch_optional(db.executor())
    .await?)
}

/// Whether the user has any session in the catalog: one of the two ways a
/// user may be mentioned (plan decision P5).
///
/// # Arguments
/// * `db` - the catalog's store.
/// * `catalog_id` - the catalog.
/// * `user_id` - the user.
///
/// # Errors
/// [`OkfError::StoreUnavailable`] or [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "coord.sessions.has_any"))]
pub async fn has_any(db: &CatalogDb, catalog_id: i64, user_id: &str) -> Result<bool, OkfError> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM coord_sessions WHERE catalog_id = $1 AND user_id = $2)",
    )
    .bind(catalog_id)
    .bind(user_id)
    .fetch_one(db.executor())
    .await?)
}

/// The statement behind [`active_total`]. It names no catalog, so the global
/// `coord_sessions_last_seen` index (migration 0021) serves it.
pub(crate) const ACTIVE_TOTAL_SQL: &str =
    "SELECT count(*) FROM coord_sessions WHERE last_seen >= $1";

/// How many sessions were seen at or after `since`, in every catalog on one
/// store: the `cluster_stats` housekeeping job stores it for
/// `okf.coord.sessions.active`, one store at a time.
///
/// # Arguments
/// * `executor` - the store (a pool, or a connection the caller bounded).
/// * `since` - the start of the active window (now minus `ACTIVE_WINDOW`).
///
/// # Returns
/// The number of active sessions.
///
/// # Errors
/// [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "coord.sessions.active_total"))]
pub async fn active_total<'e>(
    executor: impl PgExecutor<'e>,
    since: DateTime<Utc>,
) -> Result<i64, OkfError> {
    Ok(sqlx::query_scalar(ACTIVE_TOTAL_SQL)
        .bind(since)
        .fetch_one(executor)
        .await?)
}

/// Wraps a `DELETE FROM coord_sessions` so it also stamps the deleted
/// identities' unacknowledged mentions (issue #1618, review of PR #1621):
/// `orphan_seq` gets the next value of `coord_mention_orphan_seq` and
/// `target_last_seen` the identity's last call. The foreign key then sets
/// their target to NULL, at the end of the statement, so they become mentions
/// of the user; the stamp lets `announce` tell the user's other identities
/// about them once, by the `noticed_orphan_seq` cursor, although their ids
/// may already be below those identities' `noticed_mention_id`. The
/// statement returns how many identities it deleted. Run it only after
/// `lock_orphans`, in the same transaction.
///
/// The `UPDATE` reads the snapshot taken before the statement, so it still
/// sees the mentions' targets; the `DELETE` it joins returns exactly the rows
/// deleted, so a row skipped on the re-check stamps nothing.
///
/// The `= ANY (ARRAY(...))` condition makes the mentions a lookup of the
/// batch's ids in `coord_mentions_session` (migration 0020), so the stamp
/// costs what the batch's own mentions cost, however many the store holds.
macro_rules! orphan_mentions {
    ($delete:literal) => {
        concat!(
            "WITH gone AS (",
            $delete,
            " RETURNING id, last_seen), \
             stamped AS (UPDATE coord_mentions n \
                 SET orphan_seq = nextval('coord_mention_orphan_seq'), \
                     target_last_seen = g.last_seen \
                 FROM gone g \
                 WHERE n.target_session_id = ANY (ARRAY(SELECT id FROM gone)) \
                   AND n.target_session_id = g.id AND n.acknowledged_at IS NULL) \
             SELECT count(*) FROM gone"
        )
    };
}

/// Takes the store's lock on stamping deleted identities' mentions, held to
/// the end of the transaction (review of PR #1621). Stamps then commit in
/// the order of their `orphan_seq`: a stamp taken later waits for the earlier
/// one's commit, so an identity's `noticed_orphan_seq`, moved to the highest
/// stamp it was told, never passes one that is still to commit. Identity
/// deletions are housekeeping batches and key cleanups, so serializing them
/// costs little; a wait is bounded by the caller's `lock_timeout`.
///
/// # Arguments
/// * `conn` - the deleting transaction's connection (a transaction: on a
///   bare connection the lock would end with the statement).
///
/// # Errors
/// [`OkfError::Database`], including the caller's lock timeout.
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "coord.sessions.lock_orphans"))]
async fn lock_orphans<C>(conn: &mut C) -> Result<(), OkfError>
where
    C: Send,
    for<'c> &'c mut C: PgExecutor<'c>,
{
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('okf.coord_mention_orphans', 0))")
        .execute(&mut *conn)
        .await?;
    Ok(())
}

/// The statement behind [`prune`]. It names no catalog, so the global
/// `coord_sessions_last_seen` index (migration 0021) serves it; the
/// catalog-led `coord_sessions_seen` would scan and sort the whole table for
/// each batch. A test pins the plan.
///
/// It deletes through `orphan_mentions!`, so the deleted identities' open
/// mentions are stamped for the notice.
pub(crate) const PRUNE_SQL: &str = orphan_mentions!(
    "DELETE FROM coord_sessions WHERE last_seen < $1 AND id IN ( \
         SELECT id FROM coord_sessions WHERE last_seen < $1 ORDER BY last_seen LIMIT $2)"
);

/// Deletes up to `limit` identities last seen before `older_than` (now minus
/// `[coordination] identity_idle_expiry`), in every catalog of the store.
/// The unacknowledged mentions aimed at a deleted identity become mentions of
/// its user (the foreign key sets `target_session_id` to NULL, migration
/// 0022), which every other identity of the user sees.
///
/// The eligibility test is repeated on the outer statement: after a wait on a
/// row lock PostgreSQL re-checks only the outer `WHERE`, so a row refreshed by a
/// concurrent writer in the meantime is skipped rather than deleted.
///
/// # Arguments
/// * `conn` - a store transaction (housekeeping's bounded one); `lock_orphans` holds
///   its lock to the commit.
/// * `older_than` - the cutoff.
/// * `limit` - the most rows one call deletes, so a step stays bounded.
///
/// # Returns
/// How many sessions were deleted.
///
/// # Errors
/// [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "coord.sessions.prune"))]
pub async fn prune<C>(conn: &mut C, older_than: DateTime<Utc>, limit: i64) -> Result<u64, OkfError>
where
    C: Send,
    for<'c> &'c mut C: PgExecutor<'c>,
{
    lock_orphans(conn).await?;
    let deleted: i64 = sqlx::query_scalar(PRUNE_SQL)
        .bind(older_than)
        .bind(limit)
        .fetch_one(&mut *conn)
        .await?;
    // `count(*)` is never negative.
    Ok(deleted.unsigned_abs())
}

/// The statement behind [`delete_credentials`]: a batch of the identities of
/// the given credentials, in every catalog of the store, through the
/// `coord_sessions_credential` index (migration 0022). A test pins the plan.
/// Like [`PRUNE_SQL`], it stamps the deleted identities' open mentions.
pub(crate) const DELETE_CREDENTIALS_SQL: &str = orphan_mentions!(
    "DELETE FROM coord_sessions WHERE id IN ( \
         SELECT id FROM coord_sessions WHERE credential = ANY($1) LIMIT $2)"
);

/// Deletes up to `limit` identities of the given credentials, in every
/// catalog of the store: the identities of a revoked, expired or deleted API
/// key or OAuth grant. As with [`prune`], their unacknowledged mentions
/// become mentions of their user.
///
/// # Arguments
/// * `conn` - a store transaction (housekeeping's bounded one, or the store
///   cleanup's); `lock_orphans` holds its lock to the commit.
/// * `credentials` - credential digests
///   ([`crate::coord::session::digest_by_id`]), never raw key ids.
/// * `limit` - the most rows one call deletes, so a step stays bounded.
///
/// # Returns
/// How many identities were deleted.
///
/// # Errors
/// [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "coord.sessions.delete_credentials"))]
pub async fn delete_credentials<C>(
    conn: &mut C,
    credentials: &[String],
    limit: i64,
) -> Result<u64, OkfError>
where
    C: Send,
    for<'c> &'c mut C: PgExecutor<'c>,
{
    if credentials.is_empty() {
        return Ok(0);
    }
    lock_orphans(conn).await?;
    let deleted: i64 = sqlx::query_scalar(DELETE_CREDENTIALS_SQL)
        .bind(credentials)
        .bind(limit)
        .fetch_one(&mut *conn)
        .await?;
    // `count(*)` is never negative.
    Ok(deleted.unsigned_abs())
}
