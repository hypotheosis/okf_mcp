//! Coordination rooms and their members (plan decisions P3 and P5).
//!
//! Membership and the read cursor belong to the user, not to one session: a
//! session expires after a day, and a per-session cursor would forget the
//! user's rooms overnight. A message the user wrote never counts as unread
//! for them, here or anywhere else.

use chrono::{DateTime, Utc};
use sqlx::PgExecutor;

use crate::error::OkfError;
use crate::store::catalogs::is_unique_violation;
use crate::store::changesets;
use crate::stores::CatalogDb;

/// A live room.
// `sqlx::FromRow` reads a row by column name.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct RoomRow {
    /// The room id.
    pub id: i64,
    /// The name, unique among the catalog's live rooms.
    pub name: String,
    /// The topic (content: never logged).
    pub topic: String,
    /// The concept the room's conclusions are meant for, if any.
    pub concept_path: Option<String>,
    /// The creator's user id.
    pub created_by: String,
    /// When the room was created.
    pub created_at: DateTime<Utc>,
    /// When the newest message was posted (creation time before any).
    pub last_message_at: DateTime<Utc>,
}

/// A live room as one user sees it.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct ListedRoom {
    /// The room id.
    pub id: i64,
    /// The name.
    pub name: String,
    /// The topic (content: never logged).
    pub topic: String,
    /// The concept the room's conclusions are meant for, if any.
    pub concept_path: Option<String>,
    /// The creator's user id.
    pub created_by: String,
    /// When the room was created.
    pub created_at: DateTime<Utc>,
    /// When the newest message was posted.
    pub last_message_at: DateTime<Utc>,
    /// Whether the user is a member.
    pub joined: bool,
    /// Messages after the user's cursor that the user did not write; 0 for a
    /// room the user has not joined.
    pub unread: i64,
}

/// A room to create.
#[derive(Debug, Clone, Copy)]
pub struct NewRoom<'a> {
    /// The name, already checked ([`crate::coord::text::check_room_name`]).
    pub name: &'a str,
    /// The topic, already checked.
    pub topic: &'a str,
    /// The concept path, already normalised.
    pub concept_path: Option<&'a str>,
    /// The creating user's id, who becomes the first member.
    pub created_by: &'a str,
}

/// Creates a live room and adds its creator as a member.
///
/// Takes the catalog lock, then an advisory lock per catalog before it counts
/// the live rooms. The catalog lock is `FOR KEY SHARE`, which two creators
/// hold at once, so without the advisory lock both could count one room
/// below the limit and both insert.
///
/// # Arguments
/// * `db` - the catalog's store.
/// * `catalog_id` - the catalog.
/// * `room` - the room.
/// * `max_live_rooms` - `[coordination] max_live_rooms`.
/// * `now` - the server clock.
///
/// # Returns
/// The new room's id.
///
/// # Errors
/// * [`OkfError::LimitExceeded`] (`coord_rooms`) at the limit.
/// * [`OkfError::AlreadyExists`] when a live room has the name.
/// * [`OkfError::Refused`] when the catalog is gone.
/// * [`OkfError::StoreUnavailable`] or [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "coord.rooms.create"))]
pub async fn create(
    db: &CatalogDb,
    catalog_id: i64,
    room: &NewRoom<'_>,
    max_live_rooms: u32,
    now: DateTime<Utc>,
) -> Result<i64, OkfError> {
    let mut tx = db.begin().await?;
    changesets::lock_catalog(&mut tx, catalog_id).await?;
    sqlx::query(
        "SELECT pg_advisory_xact_lock(hashtextextended('okf.coord_rooms:' || $1::text, 0))",
    )
    .bind(catalog_id)
    .execute(&mut tx)
    .await?;
    let live: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM coord_rooms WHERE catalog_id = $1 AND archived_at IS NULL",
    )
    .bind(catalog_id)
    .fetch_one(&mut tx)
    .await?;
    if live >= i64::from(max_live_rooms) {
        return Err(OkfError::LimitExceeded {
            limit: "coord_rooms",
            reason: format!(
                "this catalog already has {max_live_rooms} live rooms; archive one first"
            ),
        });
    }
    let inserted = sqlx::query_scalar(
        "INSERT INTO coord_rooms \
             (catalog_id, name, topic, concept_path, created_by, created_at, last_message_at) \
         VALUES ($1, $2, $3, $4, $5, $6, $6) RETURNING id",
    )
    .bind(catalog_id)
    .bind(room.name)
    .bind(room.topic)
    .bind(room.concept_path)
    .bind(room.created_by)
    .bind(now)
    .fetch_one(&mut tx)
    .await;
    let id: i64 = match inserted {
        Ok(id) => id,
        // The live-name unique index: the name is taken.
        Err(error) if is_unique_violation(&error) => {
            return Err(OkfError::AlreadyExists {
                path: room.name.to_string(),
            })
        }
        Err(error) => return Err(error.into()),
    };
    sqlx::query(
        "INSERT INTO coord_members (room_id, user_id, read_cursor, joined_at) \
         VALUES ($1, $2, 0, $3)",
    )
    .bind(id)
    .bind(room.created_by)
    .bind(now)
    .execute(&mut tx)
    .await?;
    tx.commit().await?;
    Ok(id)
}

/// The catalog's live rooms as `user_id` sees them, by name.
///
/// `unread` counts the messages after the user's cursor that someone else
/// wrote. It is the definition everywhere: `inbox`, the piggyback notice and
/// the watermark eligibility of plan decision P6.
///
/// # Arguments
/// * `db` - the catalog's store.
/// * `catalog_id` - the catalog.
/// * `user_id` - the viewing user.
///
/// # Returns
/// Every live room, at most `max_live_rooms` of them.
///
/// # Errors
/// [`OkfError::StoreUnavailable`] or [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "coord.rooms.list"))]
pub async fn list(
    db: &CatalogDb,
    catalog_id: i64,
    user_id: &str,
) -> Result<Vec<ListedRoom>, OkfError> {
    Ok(sqlx::query_as(
        "SELECT r.id, r.name, r.topic, r.concept_path, r.created_by, r.created_at, \
                r.last_message_at, (m.user_id IS NOT NULL) AS joined, \
                CASE WHEN m.user_id IS NULL THEN 0 ELSE ( \
                    SELECT count(*) FROM coord_messages x \
                    WHERE x.room_id = r.id AND x.id > m.read_cursor \
                      AND x.author_user_id <> $2) END AS unread \
         FROM coord_rooms r \
         LEFT JOIN coord_members m ON m.room_id = r.id AND m.user_id = $2 \
         WHERE r.catalog_id = $1 AND r.archived_at IS NULL \
         ORDER BY r.name",
    )
    .bind(catalog_id)
    .bind(user_id)
    .fetch_all(db.executor())
    .await?)
}

/// A live room as the web console lists it: no per-user fields, and the
/// number of messages it holds.
// `sqlx::FromRow` reads a row by column name.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct RoomOverview {
    /// The name.
    pub name: String,
    /// The topic (content: never logged).
    pub topic: String,
    /// The concept the room's conclusions are meant for, if any.
    pub concept_path: Option<String>,
    /// When the newest message was posted (creation time before any).
    pub last_message_at: DateTime<Utc>,
    /// How many messages the room holds.
    pub message_count: i64,
}

/// Every live room of the catalog with its message count, by name. A pure
/// read: it touches no membership, read position or presence.
///
/// # Arguments
/// * `db` - the catalog's store.
/// * `catalog_id` - the catalog.
///
/// # Returns
/// Every live room, at most `max_live_rooms` of them.
///
/// # Errors
/// [`OkfError::StoreUnavailable`] or [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "coord.rooms.overview"))]
pub async fn overview(db: &CatalogDb, catalog_id: i64) -> Result<Vec<RoomOverview>, OkfError> {
    Ok(sqlx::query_as(
        "SELECT r.name, r.topic, r.concept_path, r.last_message_at, \
                (SELECT count(*) FROM coord_messages x WHERE x.room_id = r.id) AS message_count \
         FROM coord_rooms r \
         WHERE r.catalog_id = $1 AND r.archived_at IS NULL \
         ORDER BY r.name",
    )
    .bind(catalog_id)
    .fetch_all(db.executor())
    .await?)
}

/// The live room called `name`.
///
/// # Arguments
/// * `db` - the catalog's store.
/// * `catalog_id` - the catalog.
/// * `name` - the room name.
///
/// # Returns
/// The room, or `None` if no live room has the name.
///
/// # Errors
/// [`OkfError::StoreUnavailable`] or [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "coord.rooms.by_name"))]
pub async fn by_name(
    db: &CatalogDb,
    catalog_id: i64,
    name: &str,
) -> Result<Option<RoomRow>, OkfError> {
    Ok(sqlx::query_as(
        "SELECT id, name, topic, concept_path, created_by, created_at, last_message_at \
         FROM coord_rooms WHERE catalog_id = $1 AND name = $2 AND archived_at IS NULL",
    )
    .bind(catalog_id)
    .bind(name)
    .fetch_optional(db.executor())
    .await?)
}

/// The user's read cursor in a live room of the catalog.
///
/// # Arguments
/// * `db` - the catalog's store.
/// * `catalog_id` - the catalog.
/// * `room_id` - the room.
/// * `user_id` - the user.
///
/// # Returns
/// The cursor, or `None` when the room is not live in this catalog or the
/// user is not a member.
///
/// # Errors
/// [`OkfError::StoreUnavailable`] or [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "coord.rooms.cursor"))]
pub async fn cursor(
    db: &CatalogDb,
    catalog_id: i64,
    room_id: i64,
    user_id: &str,
) -> Result<Option<i64>, OkfError> {
    Ok(sqlx::query_scalar(
        "SELECT m.read_cursor FROM coord_members m JOIN coord_rooms r ON r.id = m.room_id \
         WHERE r.catalog_id = $1 AND r.id = $2 AND r.archived_at IS NULL AND m.user_id = $3",
    )
    .bind(catalog_id)
    .bind(room_id)
    .bind(user_id)
    .fetch_optional(db.executor())
    .await?)
}

/// The user's read cursor in a live room and how many messages after it
/// someone else wrote (the same `unread` as [`list`]).
///
/// # Arguments
/// * `db` - the catalog's store.
/// * `catalog_id` - the catalog.
/// * `room_id` - the room.
/// * `user_id` - the user.
///
/// # Returns
/// `(cursor, unread)`, or `None` when the room is not live in this catalog or
/// the user is not a member.
///
/// # Errors
/// [`OkfError::StoreUnavailable`] or [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "coord.rooms.read_state"))]
pub async fn read_state(
    db: &CatalogDb,
    catalog_id: i64,
    room_id: i64,
    user_id: &str,
) -> Result<Option<(i64, i64)>, OkfError> {
    Ok(sqlx::query_as(
        "SELECT m.read_cursor, ( \
             SELECT count(*) FROM coord_messages x \
             WHERE x.room_id = r.id AND x.id > m.read_cursor AND x.author_user_id <> $3) \
         FROM coord_members m JOIN coord_rooms r ON r.id = m.room_id \
         WHERE r.catalog_id = $1 AND r.id = $2 AND r.archived_at IS NULL AND m.user_id = $3",
    )
    .bind(catalog_id)
    .bind(room_id)
    .bind(user_id)
    .fetch_optional(db.executor())
    .await?)
}

/// Archives a live room. Who may is the caller's decision.
///
/// # Arguments
/// * `db` - the catalog's store.
/// * `catalog_id` - the catalog.
/// * `room_id` - the room.
/// * `now` - the server clock.
///
/// # Returns
/// `true` if the room was live and is now archived.
///
/// # Errors
/// [`OkfError::Refused`] when the catalog is gone; [`OkfError::StoreUnavailable`]
/// or [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "coord.rooms.archive"))]
pub async fn archive(
    db: &CatalogDb,
    catalog_id: i64,
    room_id: i64,
    now: DateTime<Utc>,
) -> Result<bool, OkfError> {
    let mut tx = db.begin().await?;
    changesets::lock_catalog(&mut tx, catalog_id).await?;
    let archived = sqlx::query(
        "UPDATE coord_rooms SET archived_at = $3 \
         WHERE catalog_id = $1 AND id = $2 AND archived_at IS NULL",
    )
    .bind(catalog_id)
    .bind(room_id)
    .bind(now)
    .execute(&mut tx)
    .await?
    .rows_affected();
    tx.commit().await?;
    Ok(archived == 1)
}

/// Makes `user_id` a member of a live room. A user who is already a member
/// keeps their cursor; a new member's cursor starts at the room's newest
/// message, so joining never floods their unread counts.
///
/// # Arguments
/// * `db` - the catalog's store.
/// * `catalog_id` - the catalog.
/// * `room_id` - the room.
/// * `user_id` - the joining user.
/// * `now` - the server clock.
///
/// # Returns
/// `true` if the room is live in this catalog (the user is now a member),
/// `false` if it is not.
///
/// # Errors
/// [`OkfError::Refused`] when the catalog is gone; [`OkfError::StoreUnavailable`]
/// or [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "coord.rooms.join"))]
pub async fn join(
    db: &CatalogDb,
    catalog_id: i64,
    room_id: i64,
    user_id: &str,
    now: DateTime<Utc>,
) -> Result<bool, OkfError> {
    let mut tx = db.begin().await?;
    changesets::lock_catalog(&mut tx, catalog_id).await?;
    // A data-modifying CTE runs whether or not the outer query reads it, so
    // the insert happens and the outer query only reports the room's state.
    let live: bool = sqlx::query_scalar(
        "WITH room AS ( \
             SELECT id FROM coord_rooms \
             WHERE catalog_id = $1 AND id = $2 AND archived_at IS NULL), \
         joined AS ( \
             INSERT INTO coord_members (room_id, user_id, read_cursor, joined_at) \
             SELECT room.id, $3, \
                    COALESCE((SELECT max(id) FROM coord_messages WHERE room_id = room.id), 0), \
                    $4 \
             FROM room \
             ON CONFLICT (room_id, user_id) DO NOTHING) \
         SELECT EXISTS (SELECT 1 FROM room)",
    )
    .bind(catalog_id)
    .bind(room_id)
    .bind(user_id)
    .bind(now)
    .fetch_one(&mut tx)
    .await?;
    tx.commit().await?;
    Ok(live)
}

/// Removes `user_id` from a room, forgetting their cursor.
///
/// # Arguments
/// * `db` - the catalog's store.
/// * `catalog_id` - the catalog.
/// * `room_id` - the room.
/// * `user_id` - the leaving user.
///
/// # Returns
/// `true` if the user was a member.
///
/// # Errors
/// [`OkfError::Refused`] when the catalog is gone; [`OkfError::StoreUnavailable`]
/// or [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "coord.rooms.leave"))]
pub async fn leave(
    db: &CatalogDb,
    catalog_id: i64,
    room_id: i64,
    user_id: &str,
) -> Result<bool, OkfError> {
    let mut tx = db.begin().await?;
    changesets::lock_catalog(&mut tx, catalog_id).await?;
    let removed = sqlx::query(
        "DELETE FROM coord_members m USING coord_rooms r \
         WHERE m.room_id = r.id AND r.catalog_id = $1 AND r.id = $2 AND m.user_id = $3",
    )
    .bind(catalog_id)
    .bind(room_id)
    .bind(user_id)
    .execute(&mut tx)
    .await?
    .rows_affected();
    tx.commit().await?;
    Ok(removed == 1)
}

/// The statement behind [`auto_archive`]. It names no catalog, so the partial
/// `coord_rooms_idle` index (migration 0021) serves it. A test pins the plan.
pub(crate) const AUTO_ARCHIVE_SQL: &str = "UPDATE coord_rooms SET archived_at = $2 \
     WHERE archived_at IS NULL AND last_message_at < $1 AND id IN ( \
         SELECT id FROM coord_rooms WHERE archived_at IS NULL AND last_message_at < $1 \
         ORDER BY last_message_at LIMIT $3)";

/// Archives up to `limit` live rooms whose newest message (or creation) is
/// older than `idle_before`, in every catalog of the store.
///
/// The eligibility test is repeated on the outer statement: after a wait on a
/// row lock PostgreSQL re-checks only the outer `WHERE`, so a row refreshed by a
/// concurrent writer in the meantime is skipped rather than archived.
///
/// # Arguments
/// * `conn` - a store connection or transaction (housekeeping's bounded one).
/// * `idle_before` - the cutoff for `last_message_at`.
/// * `now` - the server clock, stored as `archived_at`.
/// * `limit` - the most rooms one call archives.
///
/// # Returns
/// How many rooms were archived.
///
/// # Errors
/// [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "coord.rooms.auto_archive"))]
pub async fn auto_archive<C>(
    conn: &mut C,
    idle_before: DateTime<Utc>,
    now: DateTime<Utc>,
    limit: i64,
) -> Result<u64, OkfError>
where
    C: Send,
    for<'c> &'c mut C: PgExecutor<'c>,
{
    Ok(sqlx::query(AUTO_ARCHIVE_SQL)
        .bind(idle_before)
        .bind(now)
        .bind(limit)
        .execute(&mut *conn)
        .await?
        .rows_affected())
}

/// The statement behind [`purge_archived`]. It names no catalog, so the partial
/// `coord_rooms_archived` index (migration 0021) serves it. A test pins the
/// plan.
pub(crate) const PURGE_ARCHIVED_SQL: &str =
    "DELETE FROM coord_rooms WHERE archived_at < $1 AND id IN ( \
         SELECT id FROM coord_rooms WHERE archived_at < $1 ORDER BY archived_at LIMIT $2)";

/// Deletes up to `limit` rooms archived before `archived_before`, in every
/// catalog of the store. Their members, messages and mentions cascade.
///
/// The eligibility test is repeated on the outer statement: after a wait on a
/// row lock PostgreSQL re-checks only the outer `WHERE`, so a row refreshed by a
/// concurrent writer in the meantime is skipped rather than deleted.
///
/// # Arguments
/// * `conn` - a store connection or transaction (housekeeping's bounded one).
/// * `archived_before` - the cutoff for `archived_at`.
/// * `limit` - the most rooms one call deletes.
///
/// # Returns
/// How many rooms were deleted.
///
/// # Errors
/// [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "coord.rooms.purge_archived"))]
pub async fn purge_archived<C>(
    conn: &mut C,
    archived_before: DateTime<Utc>,
    limit: i64,
) -> Result<u64, OkfError>
where
    C: Send,
    for<'c> &'c mut C: PgExecutor<'c>,
{
    Ok(sqlx::query(PURGE_ARCHIVED_SQL)
        .bind(archived_before)
        .bind(limit)
        .execute(&mut *conn)
        .await?
        .rows_affected())
}
