//! Mentions, acknowledgement and the piggyback notice (plan decisions P5
//! and P6).
//!
//! A mention aimed at a user (`target_session_id` NULL) reaches every session
//! of the user, and one acknowledgement from any session clears it for all.
//! A mention aimed at one session is in that session's inbox only.
//!
//! The notice watermarks (`noticed_message_id`, `noticed_mention_id`) are
//! per session: each session hears about an event once.

use chrono::{DateTime, Utc};

use crate::coord::session::Caller;
use crate::error::OkfError;
use crate::store::changesets;
use crate::store::coord::sessions;
use crate::stores::{bounded, CatalogDb};

/// An unacknowledged mention with the message it is in.
// `sqlx::FromRow` reads a row by column name.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct OpenMention {
    /// The mention id (what `ack` takes).
    pub id: i64,
    /// The message the mention is in.
    pub message_id: i64,
    /// The mentioned session, or `None` for a mention of the whole user.
    pub target_session_id: Option<i64>,
    /// The message's room.
    pub room_id: i64,
    /// The room's name.
    pub room_name: String,
    /// The author's user id.
    pub author_user_id: String,
    /// The author's session id, if recorded.
    pub author_session_id: Option<i64>,
    /// The author session's label, or `None` once it has expired.
    pub author_label: Option<String>,
    /// The message body (content: never logged).
    pub body: String,
    /// When the message was posted.
    pub created_at: DateTime<Utc>,
}

/// What the piggyback notice has to say, and the watermarks it advanced to.
///
/// Names only: a notice never carries message text. `mention_from_users` and
/// `mention_rooms` hold at most [`NOTICE_NAMES_MAX`] distinct values each,
/// sorted.
// `sqlx::FromRow` reads a row by column name.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct PendingNotice {
    /// Newly eligible mentions.
    pub new_mentions: i64,
    /// Their authors' user ids.
    pub mention_from_users: Vec<String>,
    /// Their rooms' names.
    pub mention_rooms: Vec<String>,
    /// Newly eligible unread messages.
    pub unread_messages: i64,
    /// How many rooms they are in.
    pub unread_rooms: i64,
    /// The highest message id announced, or 0.
    pub max_message_id: i64,
    /// The highest mention id announced, or 0.
    pub max_mention_id: i64,
}

/// The most names a [`PendingNotice`] lists.
pub const NOTICE_NAMES_MAX: i64 = 5;

/// The unacknowledged mentions aimed at the user or at this session, oldest
/// first, with their messages, rooms and authors.
///
/// # Arguments
/// * `db` - the catalog's store.
/// * `catalog_id` - the catalog.
/// * `user_id` - the mentioned user.
/// * `session_id` - the calling session (its own session mentions count).
/// * `after` - only mentions with an id above this (0 for all).
/// * `limit` - the most mentions to return; ask for one more than you show
///   to learn whether there are more.
///
/// # Returns
/// The mentions, by id.
///
/// # Errors
/// [`OkfError::StoreUnavailable`] or [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "coord.mentions.open_for"))]
pub async fn open_for(
    db: &CatalogDb,
    catalog_id: i64,
    user_id: &str,
    session_id: i64,
    after: i64,
    limit: i64,
) -> Result<Vec<OpenMention>, OkfError> {
    Ok(sqlx::query_as(
        "SELECT n.id, n.message_id, n.target_session_id, r.id AS room_id, r.name AS room_name, \
                m.author_user_id, m.author_session_id, s.label AS author_label, m.body, \
                m.created_at \
         FROM coord_mentions n \
         JOIN coord_messages m ON m.id = n.message_id \
         JOIN coord_rooms r ON r.id = m.room_id AND r.catalog_id = $1 \
         LEFT JOIN coord_sessions s ON s.id = m.author_session_id \
         WHERE n.target_user_id = $2 AND n.acknowledged_at IS NULL \
           AND (n.target_session_id IS NULL OR n.target_session_id = $3) AND n.id > $4 \
         ORDER BY n.id LIMIT $5",
    )
    .bind(catalog_id)
    .bind(user_id)
    .bind(session_id)
    .bind(after)
    .bind(limit)
    .fetch_all(db.executor())
    .await?)
}

/// Acknowledges the given mentions the caller may see; ids that are not the
/// caller's (or do not exist) are ignored, so `ack` cannot probe.
///
/// # Arguments
/// * `db` - the catalog's store.
/// * `catalog_id` - the catalog.
/// * `user_id` - the acknowledging user.
/// * `session_id` - the acknowledging session.
/// * `ids` - mention ids.
/// * `now` - the server clock.
///
/// # Returns
/// How many mentions were acknowledged by this call.
///
/// # Errors
/// [`OkfError::Refused`] when the catalog is gone; [`OkfError::StoreUnavailable`]
/// or [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "coord.mentions.ack"))]
pub async fn ack(
    db: &CatalogDb,
    catalog_id: i64,
    user_id: &str,
    session_id: i64,
    ids: &[i64],
    now: DateTime<Utc>,
) -> Result<u64, OkfError> {
    acknowledge(db, catalog_id, user_id, session_id, Some(ids), now).await
}

/// Acknowledges every open mention the caller may see.
///
/// # Arguments
/// As [`ack`], without `ids`.
///
/// # Returns
/// How many mentions were acknowledged by this call.
///
/// # Errors
/// As [`ack`].
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "coord.mentions.ack_all"))]
pub async fn ack_all(
    db: &CatalogDb,
    catalog_id: i64,
    user_id: &str,
    session_id: i64,
    now: DateTime<Utc>,
) -> Result<u64, OkfError> {
    acknowledge(db, catalog_id, user_id, session_id, None, now).await
}

/// What [`ack`] and [`ack_all`] share: `ids` of `None` means every open
/// mention the caller may see.
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "coord.mentions.acknowledge"))]
async fn acknowledge(
    db: &CatalogDb,
    catalog_id: i64,
    user_id: &str,
    session_id: i64,
    ids: Option<&[i64]>,
    now: DateTime<Utc>,
) -> Result<u64, OkfError> {
    let mut tx = db.begin().await?;
    changesets::lock_catalog(&mut tx, catalog_id).await?;
    let acknowledged = sqlx::query(
        "UPDATE coord_mentions n SET acknowledged_at = $4 \
         FROM coord_messages m JOIN coord_rooms r ON r.id = m.room_id \
         WHERE n.message_id = m.id AND r.catalog_id = $1 \
           AND n.target_user_id = $2 AND n.acknowledged_at IS NULL \
           AND (n.target_session_id IS NULL OR n.target_session_id = $3) \
           AND ($5::bigint[] IS NULL OR n.id = ANY($5))",
    )
    .bind(catalog_id)
    .bind(user_id)
    .bind(session_id)
    .bind(now)
    .bind(ids)
    .execute(&mut tx)
    .await?
    .rows_affected();
    tx.commit().await?;
    Ok(acknowledged)
}

/// Moves a session's `noticed_mention_id` up to `to`, but only when it is
/// still at or above `after`, the id the page started from.
///
/// A page that starts above the watermark skipped mentions nobody has been
/// told about; moving the watermark past them would give them no notice. So
/// a continuation page (`after` above the watermark) leaves it alone.
///
/// # Arguments
/// * `db` - the catalog's store.
/// * `catalog_id` - the catalog.
/// * `session_id` - the session whose watermark moves.
/// * `user_id` - its user (a session of another user is never touched).
/// * `after` - the page's `after_mention` (0 when the page started at the
///   beginning).
/// * `to` - the highest mention id the page returned.
///
/// # Returns
/// `true` if the watermark was at or above `after` (it moves only up, so it
/// may already have been at or above `to`).
///
/// # Errors
/// [`OkfError::Refused`] when the catalog is gone; [`OkfError::StoreUnavailable`]
/// or [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "coord.mentions.advance_noticed"))]
pub async fn advance_noticed(
    db: &CatalogDb,
    catalog_id: i64,
    session_id: i64,
    user_id: &str,
    after: i64,
    to: i64,
) -> Result<bool, OkfError> {
    let mut tx = db.begin().await?;
    changesets::lock_catalog(&mut tx, catalog_id).await?;
    let moved = sqlx::query(
        "UPDATE coord_sessions SET noticed_mention_id = GREATEST(noticed_mention_id, $5) \
         WHERE catalog_id = $1 AND id = $2 AND user_id = $3 AND noticed_mention_id >= $4",
    )
    .bind(catalog_id)
    .bind(session_id)
    .bind(user_id)
    .bind(after)
    .bind(to)
    .execute(&mut tx)
    .await?
    .rows_affected();
    tx.commit().await?;
    Ok(moved == 1)
}

/// What a session has not yet been told, in one statement, and marks it told.
///
/// The eligible events are those of plan decision P6:
/// * a message is eligible when its id is above the session's
///   `noticed_message_id` **and** above the user's read cursor in its room,
///   its room is live and joined by the user, and the user did not write it;
/// * a mention is eligible when its id is above `noticed_mention_id`, it is
///   unacknowledged, and it targets the user or this session.
///
/// The statement counts them, advances each watermark to the highest id it
/// counted, and returns the counts, all in one round trip. It locks the
/// session's row first, so two concurrent notices for one session cannot
/// announce the same event twice. It reads no message or mention text.
///
/// # Arguments
/// * `db` - the catalog's store.
/// * `catalog_id` - the catalog.
/// * `session_id` - the session being told.
/// * `user_id` - the session's user.
///
/// # Returns
/// The counts, all zero when nothing is new or the session no longer exists.
///
/// # Errors
/// [`OkfError::Refused`] when the catalog is gone; [`OkfError::StoreUnavailable`]
/// or [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "coord.mentions.pending_notice"))]
pub async fn pending_notice(
    db: &CatalogDb,
    catalog_id: i64,
    session_id: i64,
    user_id: &str,
) -> Result<PendingNotice, OkfError> {
    let mut tx = db.begin().await?;
    changesets::lock_catalog(&mut tx, catalog_id).await?;
    let notice = announce(&mut tx, catalog_id, session_id, user_id).await?;
    tx.commit().await?;
    Ok(notice)
}

/// [`pending_notice`] for the piggyback on a tool call: it finds the
/// caller's session itself (P2's order, never creating one) and gives every
/// wait a database-side bound, in one transaction.
///
/// Before each statement, `lock_timeout` and `statement_timeout` are set to
/// what is left before `deadline` less [`bounded::DEADLINE_MARGIN`]
/// ([`bounded::bound_until`]), so PostgreSQL gives up and hands the
/// connection back before the caller's own timeout drops the future, however
/// the time was spent on the earlier statements. Nothing is committed once
/// the time has run out. A caller with no session costs one indexed read and no
/// catalog lock.
///
/// # Arguments
/// * `db` - the catalog's store.
/// * `catalog_id` - the catalog.
/// * `caller` - who is calling; only its user and header digest are used.
/// * `deadline` - when the caller's own timeout fires.
///
/// # Returns
/// The counts, or `None` when the caller has no session in the catalog.
///
/// # Errors
/// As [`pending_notice`], plus a bound giving way
/// ([`crate::stores::bounded::is_timeout`]).
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "coord.mentions.pending_notice_for"))]
pub async fn pending_notice_for(
    db: &CatalogDb,
    catalog_id: i64,
    caller: &Caller,
    deadline: tokio::time::Instant,
) -> Result<Option<PendingNotice>, OkfError> {
    let margin = bounded::DEADLINE_MARGIN;
    let mut tx = db.begin().await?;
    bounded::bound_until(&mut tx, deadline, margin).await?;
    let Some(session_id) = sessions::resolve(&mut tx, catalog_id, caller).await? else {
        // Dropping the transaction rolls it back; nothing was written.
        return Ok(None);
    };
    bounded::bound_until(&mut tx, deadline, margin).await?;
    changesets::lock_catalog(&mut tx, catalog_id).await?;
    bounded::bound_until(&mut tx, deadline, margin).await?;
    let notice = announce(&mut tx, catalog_id, session_id, &caller.user_id).await?;
    // The commit advances the watermarks: not with the time already gone.
    if bounded::time_left(deadline, margin).is_none() {
        return Err(OkfError::Busy {
            reason: "no time left to commit a coordination notice".to_string(),
        });
    }
    tx.commit().await?;
    Ok(Some(notice))
}

/// The statement behind [`pending_notice`]: counts what is eligible and
/// advances the session's watermarks, on a transaction that already holds
/// the catalog lock.
///
/// # Arguments
/// * `conn` - the transaction's connection (pass `&mut tx`).
/// * `catalog_id` - the catalog.
/// * `session_id` - the session being told.
/// * `user_id` - the session's user.
///
/// # Errors
/// [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all)]
async fn announce<C>(
    conn: &mut C,
    catalog_id: i64,
    session_id: i64,
    user_id: &str,
) -> Result<PendingNotice, OkfError>
where
    C: Send,
    for<'c> &'c mut C: sqlx::PgExecutor<'c>,
{
    // `MATERIALIZED` makes each CTE run once, since several parts read it.
    // The `UPDATE` CTE runs even though nothing selects from it.
    sqlx::query_as(
        "WITH me AS MATERIALIZED ( \
             SELECT id, noticed_message_id, noticed_mention_id FROM coord_sessions \
             WHERE id = $1 AND catalog_id = $2 AND user_id = $3 FOR NO KEY UPDATE), \
         msgs AS MATERIALIZED ( \
             SELECT x.id, x.room_id FROM me \
             JOIN coord_members mb ON mb.user_id = $3 \
             JOIN coord_rooms r ON r.id = mb.room_id AND r.catalog_id = $2 \
                                AND r.archived_at IS NULL \
             JOIN coord_messages x ON x.room_id = mb.room_id \
                  AND x.id > GREATEST(mb.read_cursor, me.noticed_message_id) \
             WHERE x.author_user_id <> $3), \
         ments AS MATERIALIZED ( \
             SELECT n.id, m.author_user_id, r.name AS room_name FROM me \
             JOIN coord_mentions n ON n.target_user_id = $3 AND n.acknowledged_at IS NULL \
                  AND n.id > me.noticed_mention_id \
                  AND (n.target_session_id IS NULL OR n.target_session_id = $1) \
             JOIN coord_messages m ON m.id = n.message_id \
             JOIN coord_rooms r ON r.id = m.room_id AND r.catalog_id = $2), \
         advanced AS ( \
             UPDATE coord_sessions s SET \
                 noticed_message_id = GREATEST(s.noticed_message_id, \
                                               COALESCE((SELECT max(id) FROM msgs), 0)), \
                 noticed_mention_id = GREATEST(s.noticed_mention_id, \
                                               COALESCE((SELECT max(id) FROM ments), 0)) \
             FROM me WHERE s.id = me.id \
               AND (EXISTS (SELECT 1 FROM msgs) OR EXISTS (SELECT 1 FROM ments))) \
         SELECT (SELECT count(*) FROM ments) AS new_mentions, \
                COALESCE((SELECT array_agg(u) FROM ( \
                    SELECT DISTINCT author_user_id AS u FROM ments ORDER BY 1 LIMIT $4) a), \
                    '{}') AS mention_from_users, \
                COALESCE((SELECT array_agg(n) FROM ( \
                    SELECT DISTINCT room_name AS n FROM ments ORDER BY 1 LIMIT $4) b), \
                    '{}') AS mention_rooms, \
                (SELECT count(*) FROM msgs) AS unread_messages, \
                (SELECT count(DISTINCT room_id) FROM msgs) AS unread_rooms, \
                COALESCE((SELECT max(id) FROM msgs), 0) AS max_message_id, \
                COALESCE((SELECT max(id) FROM ments), 0) AS max_mention_id",
    )
    .bind(session_id)
    .bind(catalog_id)
    .bind(user_id)
    .bind(NOTICE_NAMES_MAX)
    .fetch_one(&mut *conn)
    .await
    .map_err(OkfError::from)
}
