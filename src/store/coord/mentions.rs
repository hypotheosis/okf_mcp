//! Mentions, acknowledgement and the piggyback notice (plan decisions P5
//! and P6).
//!
//! A mention aimed at a user (`target_session_id` NULL) reaches every session
//! of the user, and one acknowledgement from any session clears it for all.
//! A mention aimed at one session is in that session's inbox only.
//!
//! The notice watermarks (`noticed_message_id`, `noticed_mention_id`) are
//! per session: each session hears about an event once.
//!
//! **Mentions left on the user's other identities** (issue #1618, item 6).
//! An identity that has made no coordination call for `[coordination]
//! abandoned_after` is *quiet*; the unacknowledged mentions aimed at it are
//! shown to the user's other identities in the catalog ([`abandoned_for`]),
//! announced once to each (`announce`'s `noticed_abandoned_at`), and may be
//! acknowledged by id from any of them. A mention of an identity that is not
//! quiet is never shown elsewhere. A deleted identity's mentions have already
//! become mentions of the user (migration 0022) and show as ordinary ones.

use chrono::{DateTime, TimeDelta, Utc};
use sqlx::PgExecutor;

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
    /// For a mention whose target identity was deleted, its stamp in
    /// `coord_mention_orphan_seq` (the `noticed_orphan_seq` cursor, see
    /// [`pending_notice`]); `None` for every other mention.
    pub orphan_seq: Option<i64>,
}

/// When an identity counts as quiet: the server clock and `[coordination]
/// abandoned_after`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Quiet {
    /// The server clock.
    pub now: DateTime<Utc>,
    /// How long without a coordination call makes an identity quiet.
    pub after: TimeDelta,
}

impl Quiet {
    /// The rule a server runs with: its clock now and its `[coordination]
    /// abandoned_after`.
    ///
    /// # Arguments
    /// * `now` - the server clock.
    /// * `config` - the `[coordination]` table.
    ///
    /// # Returns
    /// The rule.
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(
            uninstrumented_fn,
            reason = "trivial accessor or conversion: returns or maps a value, a span would record nothing new"
        )
    )]
    pub fn of(now: DateTime<Utc>, config: &crate::config::CoordinationConfig) -> Self {
        Self {
            now,
            // `expect`: `CoordinationConfig::validate` bounds it to 30 days.
            after: TimeDelta::from_std(config.abandoned_after)
                .expect("abandoned_after is validated to at most 30 days"),
        }
    }

    /// The cutoff: identities last seen before it are quiet.
    ///
    /// # Returns
    /// `now - after`.
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(
            uninstrumented_fn,
            reason = "trivial accessor or conversion: returns or maps a value, a span would record nothing new"
        )
    )]
    pub fn before(self) -> DateTime<Utc> {
        self.now - self.after
    }

    /// `after` in whole seconds, as the SQL statements take it.
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(
            uninstrumented_fn,
            reason = "trivial accessor or conversion: returns or maps a value, a span would record nothing new"
        )
    )]
    fn seconds(self) -> i64 {
        self.after.num_seconds()
    }
}

/// An unacknowledged mention aimed at another, quiet identity of the caller's
/// user, as `inbox` lists it under `from_your_other_sessions`.
// `sqlx(flatten)` reads the mention's own columns into the nested struct.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct AbandonedMention {
    /// The mention and its message.
    #[sqlx(flatten)]
    pub mention: OpenMention,
    /// The quiet identity's label.
    pub addressed_label: String,
    /// The quiet identity's last coordination call.
    pub quiet_since: DateTime<Utc>,
    /// When the mention counted as left behind: the later of the identity's
    /// last call plus `abandoned_after` and the message's time. The
    /// announcement watermark is kept in these terms.
    pub abandoned_at: DateTime<Utc>,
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
    /// Newly left-behind mentions of the user's other, quiet identities.
    pub abandoned_mentions: i64,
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
                m.created_at, n.orphan_seq \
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

/// An unacknowledged mention of a user, as the web console lists it: the
/// message, its room and the session it targets.
// `sqlx::FromRow` reads a row by column name.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct UserMention {
    /// The mention id.
    pub id: i64,
    /// The message the mention is in.
    pub message_id: i64,
    /// The message's room.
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
    /// The mentioned session, or `None` for a mention of the whole user (or
    /// of a session that has since been deleted).
    pub target_session_id: Option<i64>,
    /// The mentioned session's label, or `None` without one.
    pub target_label: Option<String>,
}

/// Every unacknowledged mention of the user in the catalog, newest first: the
/// ones aimed at the user, at any of the user's sessions (quiet ones
/// included, the ones `inbox` shows as `from_your_other_sessions`) and at
/// sessions since deleted. A pure read: it advances no watermark and
/// acknowledges nothing.
///
/// # Arguments
/// * `db` - the catalog's store.
/// * `catalog_id` - the catalog.
/// * `user_id` - the mentioned user (only their own mentions are read).
/// * `limit` - the most mentions to return; ask for one more than you show
///   to learn whether there are more.
///
/// # Returns
/// The mentions, newest first.
///
/// # Errors
/// [`OkfError::StoreUnavailable`] or [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "coord.mentions.all_open_for_user"))]
pub async fn all_open_for_user(
    db: &CatalogDb,
    catalog_id: i64,
    user_id: &str,
    limit: i64,
) -> Result<Vec<UserMention>, OkfError> {
    Ok(sqlx::query_as(
        "SELECT n.id, n.message_id, r.name AS room_name, m.author_user_id, m.author_session_id, \
                a.label AS author_label, m.body, m.created_at, n.target_session_id, \
                t.label AS target_label \
         FROM coord_mentions n \
         JOIN coord_messages m ON m.id = n.message_id \
         JOIN coord_rooms r ON r.id = m.room_id AND r.catalog_id = $1 \
         LEFT JOIN coord_sessions a ON a.id = m.author_session_id \
         LEFT JOIN coord_sessions t ON t.id = n.target_session_id \
         WHERE n.target_user_id = $2 AND n.acknowledged_at IS NULL \
         ORDER BY n.id DESC LIMIT $3",
    )
    .bind(catalog_id)
    .bind(user_id)
    .bind(limit)
    .fetch_all(db.executor())
    .await?)
}

/// The joins and conditions that find the unacknowledged mentions aimed at
/// the user's other, quiet identities in a catalog. Binds: `$1` the catalog,
/// `$2` the user, `$3` the caller's identity, `$4` the server clock, `$5`
/// `abandoned_after` in seconds. The macro lets two statements share it
/// through `concat!` at compile time.
macro_rules! abandoned_rows {
    () => {
        "FROM coord_sessions s \
         JOIN coord_mentions n ON n.target_session_id = s.id AND n.acknowledged_at IS NULL \
              AND n.target_user_id = $2 \
         JOIN coord_messages m ON m.id = n.message_id \
         JOIN coord_rooms r ON r.id = m.room_id AND r.catalog_id = $1 \
         WHERE s.catalog_id = $1 AND s.user_id = $2 AND s.id <> $3 \
           AND s.last_seen < $4 - make_interval(secs => $5::float8)"
    };
}

/// The unacknowledged mentions aimed at the user's other identities in the
/// catalog that are quiet, oldest first.
///
/// # Arguments
/// * `db` - the catalog's store.
/// * `catalog_id` - the catalog.
/// * `user_id` - the caller's user (only their own mentions are read).
/// * `session_id` - the caller's identity, never counted as quiet.
/// * `quiet` - when an identity is quiet.
/// * `limit` - the most mentions to return; ask for one more than you show
///   to learn whether there are more.
///
/// # Returns
/// The mentions, by id.
///
/// # Errors
/// [`OkfError::StoreUnavailable`] or [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "coord.mentions.abandoned_for"))]
pub async fn abandoned_for(
    db: &CatalogDb,
    catalog_id: i64,
    user_id: &str,
    session_id: i64,
    quiet: Quiet,
    limit: i64,
) -> Result<Vec<AbandonedMention>, OkfError> {
    Ok(sqlx::query_as(concat!(
        "SELECT n.id, n.message_id, n.target_session_id, r.id AS room_id, \
                r.name AS room_name, m.author_user_id, m.author_session_id, \
                (SELECT a.label FROM coord_sessions a WHERE a.id = m.author_session_id) \
                    AS author_label, \
                m.body, m.created_at, NULL::bigint AS orphan_seq, \
                s.label AS addressed_label, s.last_seen AS quiet_since, \
                GREATEST(s.last_seen + make_interval(secs => $5::float8), m.created_at) AS abandoned_at ",
        abandoned_rows!(),
        " ORDER BY n.id LIMIT $6"
    ))
    .bind(catalog_id)
    .bind(user_id)
    .bind(session_id)
    .bind(quiet.now)
    .bind(quiet.seconds())
    .bind(limit)
    .fetch_all(db.executor())
    .await?)
}

/// Moves an identity's `noticed_abandoned_at` up to `to`, so the notice does
/// not announce again what `inbox` has just listed in full.
///
/// # Arguments
/// * `db` - the catalog's store.
/// * `catalog_id` - the catalog.
/// * `session_id` - the identity whose watermark moves.
/// * `user_id` - its user (another user's identity is never touched).
/// * `to` - the latest `abandoned_at` listed.
///
/// # Errors
/// [`OkfError::Refused`] when the catalog is gone; [`OkfError::StoreUnavailable`]
/// or [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "coord.mentions.advance_abandoned"))]
pub async fn advance_abandoned(
    db: &CatalogDb,
    catalog_id: i64,
    session_id: i64,
    user_id: &str,
    to: DateTime<Utc>,
) -> Result<(), OkfError> {
    let mut tx = db.begin().await?;
    changesets::lock_catalog(&mut tx, catalog_id).await?;
    // `GREATEST` ignores a NULL, so a first watermark is simply `to`.
    sqlx::query(
        "UPDATE coord_sessions SET noticed_abandoned_at = GREATEST(noticed_abandoned_at, $4) \
         WHERE catalog_id = $1 AND id = $2 AND user_id = $3",
    )
    .bind(catalog_id)
    .bind(session_id)
    .bind(user_id)
    .bind(to)
    .execute(&mut tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

/// Moves an identity's `noticed_orphan_seq` up to `to`, so the notice does
/// not announce again the mentions of deleted identities that `inbox` has
/// just listed in full.
///
/// # Arguments
/// * `db` - the catalog's store.
/// * `catalog_id` - the catalog.
/// * `session_id` - the identity whose cursor moves.
/// * `user_id` - its user (another user's identity is never touched).
/// * `to` - the highest `orphan_seq` listed.
///
/// # Errors
/// [`OkfError::Refused`] when the catalog is gone; [`OkfError::StoreUnavailable`]
/// or [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "coord.mentions.advance_orphans"))]
pub async fn advance_orphans(
    db: &CatalogDb,
    catalog_id: i64,
    session_id: i64,
    user_id: &str,
    to: i64,
) -> Result<(), OkfError> {
    let mut tx = db.begin().await?;
    changesets::lock_catalog(&mut tx, catalog_id).await?;
    sqlx::query(
        "UPDATE coord_sessions SET noticed_orphan_seq = GREATEST(noticed_orphan_seq, $4) \
         WHERE catalog_id = $1 AND id = $2 AND user_id = $3",
    )
    .bind(catalog_id)
    .bind(session_id)
    .bind(user_id)
    .bind(to)
    .execute(&mut tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

/// Acknowledges the given mentions the caller may see; ids that are not the
/// caller's (or do not exist) are ignored, so `ack` cannot probe.
///
/// The caller may see the mentions of its user, of its own identity, and of
/// its user's other identities that are quiet ([`abandoned_for`]): one
/// acknowledgement clears a mention for every identity. A mention of
/// another identity that is not quiet is ignored.
///
/// # Arguments
/// * `db` - the catalog's store.
/// * `catalog_id` - the catalog.
/// * `user_id` - the acknowledging user.
/// * `session_id` - the acknowledging session.
/// * `ids` - mention ids.
/// * `quiet` - when another identity is quiet; `quiet.now` is also the
///   acknowledgement's time.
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
    quiet: Quiet,
) -> Result<u64, OkfError> {
    acknowledge(
        db,
        catalog_id,
        user_id,
        session_id,
        Some(ids),
        quiet.now,
        Some(quiet.before()),
    )
    .await
}

/// Acknowledges every open mention of the user and of this session. It
/// leaves the mentions of the user's other identities alone, quiet or not:
/// those are acknowledged by id only, after the user has seen them.
///
/// # Arguments
/// As [`ack`], without `ids`; `now` is the acknowledgement's time.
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
    acknowledge(db, catalog_id, user_id, session_id, None, now, None).await
}

/// What [`ack`] and [`ack_all`] share: `ids` of `None` means every open
/// mention of the user and this session; `quiet_before`, when given, also
/// admits mentions of the user's other identities last seen before it.
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "coord.mentions.acknowledge"))]
async fn acknowledge(
    db: &CatalogDb,
    catalog_id: i64,
    user_id: &str,
    session_id: i64,
    ids: Option<&[i64]>,
    now: DateTime<Utc>,
    quiet_before: Option<DateTime<Utc>>,
) -> Result<u64, OkfError> {
    let mut tx = db.begin().await?;
    changesets::lock_catalog(&mut tx, catalog_id).await?;
    let acknowledged = sqlx::query(
        "UPDATE coord_mentions n SET acknowledged_at = $4 \
         FROM coord_messages m JOIN coord_rooms r ON r.id = m.room_id \
         WHERE n.message_id = m.id AND r.catalog_id = $1 \
           AND n.target_user_id = $2 AND n.acknowledged_at IS NULL \
           AND (n.target_session_id IS NULL OR n.target_session_id = $3 \
                OR ($6::timestamptz IS NOT NULL AND n.target_session_id IN ( \
                    SELECT q.id FROM coord_sessions q \
                    WHERE q.catalog_id = $1 AND q.user_id = $2 AND q.id <> $3 \
                      AND q.last_seen < $6))) \
           AND ($5::bigint[] IS NULL OR n.id = ANY($5))",
    )
    .bind(catalog_id)
    .bind(user_id)
    .bind(session_id)
    .bind(now)
    .bind(ids)
    .bind(quiet_before)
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
///   unacknowledged, and it targets the user or this session;
/// * a mention of another, quiet identity of the user (issue #1618) is
///   eligible when the time it counted as left behind (`abandoned_at`, see
///   [`AbandonedMention`]) is after the session's `noticed_abandoned_at` and
///   not after `quiet.now`;
/// * a mention whose target identity was deleted (review of PR #1621) is
///   eligible when its stamp ([`OpenMention::orphan_seq`]) is above the
///   session's `noticed_orphan_seq`, and never by its id, which the
///   session's `noticed_mention_id` may be past already. Stamps commit in
///   sequence order (the deleting statements hold one lock to the commit), so
///   the cursor never passes one still to come. One that the session was
///   already told as left on the quiet identity (the identity's last call
///   plus `abandoned_after`, or the message's time if later, is not after
///   `noticed_abandoned_at`) is passed without being counted again. It
///   counts with the mentions left behind.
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
/// * `quiet` - when another identity is quiet.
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
    quiet: Quiet,
) -> Result<PendingNotice, OkfError> {
    let mut tx = db.begin().await?;
    changesets::lock_catalog(&mut tx, catalog_id).await?;
    let notice = announce(&mut tx, catalog_id, session_id, user_id, quiet).await?;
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
/// * `caller` - who is calling; its user, credential and connection key are
///   used.
/// * `quiet` - when another identity is quiet.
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
    quiet: Quiet,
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
    let notice = announce(&mut tx, catalog_id, session_id, &caller.user_id, quiet).await?;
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
/// * `quiet` - when another identity is quiet.
///
/// # Errors
/// [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all)]
async fn announce<C>(
    conn: &mut C,
    catalog_id: i64,
    session_id: i64,
    user_id: &str,
    quiet: Quiet,
) -> Result<PendingNotice, OkfError>
where
    C: Send,
    for<'c> &'c mut C: PgExecutor<'c>,
{
    // `MATERIALIZED` makes each CTE run once, since several parts read it.
    // The `UPDATE` CTE runs even though nothing selects from it.
    sqlx::query_as(concat!(
        "WITH me AS MATERIALIZED ( \
             SELECT id, noticed_message_id, noticed_mention_id, noticed_abandoned_at, \
                    noticed_orphan_seq \
             FROM coord_sessions \
             WHERE id = $3 AND catalog_id = $1 AND user_id = $2 FOR NO KEY UPDATE), \
         msgs AS MATERIALIZED ( \
             SELECT x.id, x.room_id FROM me \
             JOIN coord_members mb ON mb.user_id = $2 \
             JOIN coord_rooms r ON r.id = mb.room_id AND r.catalog_id = $1 \
                                AND r.archived_at IS NULL \
             JOIN coord_messages x ON x.room_id = mb.room_id \
                  AND x.id > GREATEST(mb.read_cursor, me.noticed_message_id) \
             WHERE x.author_user_id <> $2), \
         ments AS MATERIALIZED ( \
             SELECT n.id, m.author_user_id, r.name AS room_name FROM me \
             JOIN coord_mentions n ON n.target_user_id = $2 AND n.acknowledged_at IS NULL \
                  AND n.id > me.noticed_mention_id \
                  AND (n.target_session_id = $3 \
                       OR (n.target_session_id IS NULL AND n.orphan_seq IS NULL)) \
             JOIN coord_messages m ON m.id = n.message_id \
             JOIN coord_rooms r ON r.id = m.room_id AND r.catalog_id = $1), \
         left_all AS MATERIALIZED ( \
             SELECT GREATEST(s.last_seen + make_interval(secs => $5::float8), m.created_at) \
                 AS at ",
        abandoned_rows!(),
        "), \
         orphans AS MATERIALIZED ( \
             SELECT n.orphan_seq, \
                    GREATEST(n.target_last_seen + make_interval(secs => $5::float8), \
                             m.created_at) AS quiet_at \
             FROM me \
             JOIN coord_mentions n ON n.target_user_id = $2 AND n.acknowledged_at IS NULL \
                  AND n.target_session_id IS NULL AND n.orphan_seq > me.noticed_orphan_seq \
             JOIN coord_messages m ON m.id = n.message_id \
             JOIN coord_rooms r ON r.id = m.room_id AND r.catalog_id = $1), \
         orphans_new AS MATERIALIZED ( \
             SELECT o.orphan_seq FROM orphans o, me \
             WHERE me.noticed_abandoned_at IS NULL OR o.quiet_at > me.noticed_abandoned_at), \
         left_new AS MATERIALIZED ( \
             SELECT l.at FROM left_all l, me \
             WHERE l.at <= $4 \
               AND (me.noticed_abandoned_at IS NULL OR l.at > me.noticed_abandoned_at)), \
         advanced AS ( \
             UPDATE coord_sessions s SET \
                 noticed_message_id = GREATEST(s.noticed_message_id, \
                                               COALESCE((SELECT max(id) FROM msgs), 0)), \
                 noticed_mention_id = GREATEST(s.noticed_mention_id, \
                                               COALESCE((SELECT max(id) FROM ments), 0)), \
                 noticed_abandoned_at = GREATEST(s.noticed_abandoned_at, \
                                                 (SELECT max(at) FROM left_new)), \
                 noticed_orphan_seq = GREATEST(s.noticed_orphan_seq, \
                                               COALESCE((SELECT max(orphan_seq) FROM orphans), 0)) \
             FROM me WHERE s.id = me.id \
               AND (EXISTS (SELECT 1 FROM msgs) OR EXISTS (SELECT 1 FROM ments) \
                    OR EXISTS (SELECT 1 FROM left_new) OR EXISTS (SELECT 1 FROM orphans))) \
         SELECT (SELECT count(*) FROM ments) AS new_mentions, \
                COALESCE((SELECT array_agg(u) FROM ( \
                    SELECT DISTINCT author_user_id AS u FROM ments ORDER BY 1 LIMIT $6) a), \
                    '{}') AS mention_from_users, \
                COALESCE((SELECT array_agg(n) FROM ( \
                    SELECT DISTINCT room_name AS n FROM ments ORDER BY 1 LIMIT $6) b), \
                    '{}') AS mention_rooms, \
                (SELECT count(*) FROM msgs) AS unread_messages, \
                (SELECT count(DISTINCT room_id) FROM msgs) AS unread_rooms, \
                COALESCE((SELECT max(id) FROM msgs), 0) AS max_message_id, \
                COALESCE((SELECT max(id) FROM ments), 0) AS max_mention_id, \
                (SELECT count(*) FROM left_new) + (SELECT count(*) FROM orphans_new) \
                    AS abandoned_mentions"
    ))
    // The binds follow `abandoned_rows!`: catalog, user, identity, clock,
    // `abandoned_after` in seconds; then the name cap.
    .bind(catalog_id)
    .bind(user_id)
    .bind(session_id)
    .bind(quiet.now)
    .bind(quiet.seconds())
    .bind(NOTICE_NAMES_MAX)
    .fetch_one(&mut *conn)
    .await
    .map_err(OkfError::from)
}

/// The statement behind [`prune`]. It names no catalog: it walks the
/// unacknowledged mentions in message order through
/// `coord_mentions_open_message` (migration 0024), so the oldest come first
/// and a batch stops at its limit. A test pins the plan.
///
/// The outer `WHERE` repeats `acknowledged_at IS NULL`: after a wait on a row
/// lock PostgreSQL re-checks only the outer condition, so a mention
/// acknowledged meanwhile is kept.
pub(crate) const PRUNE_SQL: &str = "DELETE FROM coord_mentions WHERE acknowledged_at IS NULL \
     AND id IN (SELECT n.id FROM coord_mentions n JOIN coord_messages m ON m.id = n.message_id \
                WHERE n.acknowledged_at IS NULL AND m.created_at < $1 \
                ORDER BY n.message_id LIMIT $2)";

/// Deletes up to `limit` unacknowledged mentions whose message was posted
/// before `older_than` (now minus `[coordination] mention_retention`), in
/// every catalog of the store, whether they name a user or one identity.
/// Acknowledged mentions are kept: they go with their room.
///
/// # Arguments
/// * `conn` - a store connection or transaction (housekeeping's bounded one).
/// * `older_than` - the cutoff on the message's `created_at`.
/// * `limit` - the most rows one call deletes, so a step stays bounded.
///
/// # Returns
/// How many mentions were deleted.
///
/// # Errors
/// [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "coord.mentions.prune"))]
pub async fn prune<C>(conn: &mut C, older_than: DateTime<Utc>, limit: i64) -> Result<u64, OkfError>
where
    C: Send,
    for<'c> &'c mut C: PgExecutor<'c>,
{
    Ok(sqlx::query(PRUNE_SQL)
        .bind(older_than)
        .bind(limit)
        .execute(&mut *conn)
        .await?
        .rows_affected())
}
