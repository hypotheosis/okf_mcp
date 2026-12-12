//! Coordination messages and the read cursor (plan decisions P3 and P6).
//!
//! Posting never moves the poster's cursor: that would mark other people's
//! unread messages read. The poster's own messages are left out of their
//! unread counts instead.

use chrono::{DateTime, Utc};

use crate::coord::MAX_MENTIONS;
use crate::error::OkfError;
use crate::store::changesets;
use crate::stores::CatalogDb;

/// Who a mention is aimed at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MentionTarget {
    /// The mentioned user (for a session mention, the session's user).
    pub user_id: String,
    /// One session of the user, or `None` for every session of the user.
    pub session_id: Option<i64>,
}

/// A message to post.
#[derive(Debug, Clone, Copy)]
pub struct NewMessage<'a> {
    /// The room, which must be live in the catalog.
    pub room_id: i64,
    /// The author's user id, who must be a member of the room.
    pub author_user_id: &'a str,
    /// The author's session id.
    pub author_session_id: i64,
    /// The body, already checked.
    pub body: &'a str,
    /// Who the message mentions, already resolved and validated (P5).
    pub mentions: &'a [MentionTarget],
}

/// A message as `read_room` shows it.
// `sqlx::FromRow` reads a row by column name.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct MessageRow {
    /// The message id.
    pub id: i64,
    /// The author's user id.
    pub author_user_id: String,
    /// The author's session id, if recorded.
    pub author_session_id: Option<i64>,
    /// The author session's label, or `None` once the session has expired.
    pub author_label: Option<String>,
    /// The body (content: never logged).
    pub body: String,
    /// When it was posted.
    pub created_at: DateTime<Utc>,
    /// Whether it mentions the viewer or the viewer's session.
    pub mentions_you: bool,
}

/// Who is reading a page, for `mentions_you`.
#[derive(Debug, Clone, Copy)]
pub struct Viewer<'a> {
    /// The reading user.
    pub user_id: &'a str,
    /// The reading session.
    pub session_id: i64,
}

/// Which messages of a room to read.
#[derive(Debug, Clone, Copy)]
pub struct PageRequest {
    /// The room.
    pub room_id: i64,
    /// Read messages with an id above this.
    pub after: i64,
    /// The most messages to return; ask for one more than you show to learn
    /// whether there are more.
    pub limit: i64,
}

/// Posts a message, with its mentions, and bumps the room's
/// `last_message_at`, in one transaction.
///
/// The room's liveness is checked in the statement that takes the room's row
/// lock, so a room archived while this waits is seen. The author's membership
/// is then checked in a statement of its own, with the member row locked
/// `FOR KEY SHARE`: a `leave` that committed while this waited is seen, and
/// one that comes later waits for this post. A mention of the author themselves
/// (aimed at the user, or at the posting session) is dropped: it never
/// notifies the author. Duplicate mentions are stored once.
///
/// # Arguments
/// * `db` - the catalog's store.
/// * `catalog_id` - the catalog.
/// * `new` - the message.
/// * `now` - the server clock.
///
/// # Returns
/// The message id, or `None` when the room is not live in this catalog or
/// the author is not a member of it (nothing was stored).
///
/// # Errors
/// * [`OkfError::Refused`] when the catalog is gone, when there are more
///   than [`MAX_MENTIONS`] mentions, or when a mentioned session ended
///   while this ran.
/// * [`OkfError::StoreUnavailable`] or [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "coord.messages.insert"))]
pub async fn insert(
    db: &CatalogDb,
    catalog_id: i64,
    new: &NewMessage<'_>,
    now: DateTime<Utc>,
) -> Result<Option<i64>, OkfError> {
    if new.mentions.len() > MAX_MENTIONS {
        return Err(OkfError::Refused {
            reason: format!("a message may mention at most {MAX_MENTIONS} people or sessions"),
        });
    }
    let mut tx = db.begin().await?;
    changesets::lock_catalog(&mut tx, catalog_id).await?;
    // The room row lock (this UPDATE) serialises posts to one room and makes
    // a concurrent archive visible: the WHERE is re-checked after the wait.
    let posted_to: Option<i64> = sqlx::query_scalar(
        "UPDATE coord_rooms SET last_message_at = GREATEST(last_message_at, $3) \
         WHERE id = $2 AND catalog_id = $1 AND archived_at IS NULL \
         RETURNING id",
    )
    .bind(catalog_id)
    .bind(new.room_id)
    .bind(now)
    .fetch_optional(&mut tx)
    .await?;
    if posted_to.is_none() {
        return Ok(None);
    }
    // Membership is checked in a second statement, so its snapshot starts
    // after the room lock was granted and sees a `leave` that committed while
    // this waited. `FOR KEY SHARE` keeps the row: a later `leave` (a DELETE)
    // waits for this transaction. Returning early drops `tx`, which rolls
    // the `last_message_at` bump back.
    let member: Option<i32> = sqlx::query_scalar(
        "SELECT 1 FROM coord_members WHERE room_id = $1 AND user_id = $2 FOR KEY SHARE",
    )
    .bind(new.room_id)
    .bind(new.author_user_id)
    .fetch_optional(&mut tx)
    .await?;
    if member.is_none() {
        return Ok(None);
    }
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO coord_messages (room_id, author_user_id, author_session_id, body, created_at) \
         VALUES ($1, $2, $3, $4, $5) RETURNING id",
    )
    .bind(new.room_id)
    .bind(new.author_user_id)
    .bind(new.author_session_id)
    .bind(new.body)
    .bind(now)
    .fetch_one(&mut tx)
    .await?;
    if !new.mentions.is_empty() {
        let users: Vec<&str> = new.mentions.iter().map(|m| m.user_id.as_str()).collect();
        let sessions: Vec<Option<i64>> = new.mentions.iter().map(|m| m.session_id).collect();
        // `unnest` turns two arrays into rows, pairing them by position.
        let inserted = sqlx::query(
            "INSERT INTO coord_mentions (message_id, target_user_id, target_session_id) \
             SELECT DISTINCT $1, t.u, t.s FROM unnest($2::text[], $3::bigint[]) AS t(u, s) \
             WHERE NOT (t.u = $4 AND (t.s IS NULL OR t.s = $5))",
        )
        .bind(id)
        .bind(&users)
        .bind(&sessions)
        .bind(new.author_user_id)
        .bind(new.author_session_id)
        .execute(&mut tx)
        .await;
        match inserted {
            Ok(_) => {}
            // The foreign key on `target_session_id`: that session was pruned
            // after the caller checked it was live.
            Err(sqlx::Error::Database(error)) if error.is_foreign_key_violation() => {
                return Err(OkfError::Refused {
                    reason: "a mentioned session has ended".to_string(),
                })
            }
            Err(error) => return Err(error.into()),
        }
    }
    tx.commit().await?;
    Ok(Some(id))
}

/// Reads a page of a room's messages, oldest first.
///
/// # Arguments
/// * `db` - the catalog's store.
/// * `catalog_id` - the catalog (a room of another catalog reads as empty).
/// * `request` - the room, the id to read after and the page size.
/// * `viewer` - who is reading, for `mentions_you`.
///
/// # Returns
/// Up to `request.limit` messages with an id above `request.after`.
///
/// # Errors
/// [`OkfError::StoreUnavailable`] or [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "coord.messages.page"))]
pub async fn page(
    db: &CatalogDb,
    catalog_id: i64,
    request: &PageRequest,
    viewer: &Viewer<'_>,
) -> Result<Vec<MessageRow>, OkfError> {
    Ok(sqlx::query_as(
        "SELECT m.id, m.author_user_id, m.author_session_id, s.label AS author_label, \
                m.body, m.created_at, \
                EXISTS (SELECT 1 FROM coord_mentions n WHERE n.message_id = m.id \
                          AND n.target_user_id = $4 \
                          AND (n.target_session_id IS NULL OR n.target_session_id = $5)) \
                    AS mentions_you \
         FROM coord_messages m \
         JOIN coord_rooms r ON r.id = m.room_id AND r.catalog_id = $1 \
         LEFT JOIN coord_sessions s ON s.id = m.author_session_id \
         WHERE m.room_id = $2 AND m.id > $3 \
         ORDER BY m.id LIMIT $6",
    )
    .bind(catalog_id)
    .bind(request.room_id)
    .bind(request.after)
    .bind(viewer.user_id)
    .bind(viewer.session_id)
    .bind(request.limit)
    .fetch_all(db.executor())
    .await?)
}

/// One of a room's newest unread messages, with the room it is in.
// `sqlx::FromRow` reads a row by column name; `flatten` reads the message
// columns into the nested struct.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct UnreadPreview {
    /// The room the message is in.
    pub room_id: i64,
    /// The message.
    #[sqlx(flatten)]
    pub message: MessageRow,
}

/// The newest `per_room` unread messages of each of the given rooms, for
/// `inbox`'s previews.
///
/// Unread is the definition of [`super::rooms::list`]: after the user's read
/// cursor, written by someone else. A room the user has not joined, or that
/// is archived or in another catalog, yields nothing.
///
/// # Arguments
/// * `db` - the catalog's store.
/// * `catalog_id` - the catalog.
/// * `rooms` - the rooms to preview.
/// * `per_room` - the most messages per room.
/// * `viewer` - the reading user and session, for `mentions_you`.
///
/// # Returns
/// The messages, by room id and then message id (oldest first within a room).
///
/// # Errors
/// [`OkfError::StoreUnavailable`] or [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "coord.messages.newest_unread"))]
pub async fn newest_unread(
    db: &CatalogDb,
    catalog_id: i64,
    rooms: &[i64],
    per_room: i64,
    viewer: &Viewer<'_>,
) -> Result<Vec<UnreadPreview>, OkfError> {
    Ok(sqlx::query_as(
        "SELECT x.room_id, x.id, x.author_user_id, x.author_session_id, \
                s.label AS author_label, x.body, x.created_at, \
                EXISTS (SELECT 1 FROM coord_mentions n WHERE n.message_id = x.id \
                          AND n.target_user_id = $2 \
                          AND (n.target_session_id IS NULL OR n.target_session_id = $3)) \
                    AS mentions_you \
         FROM coord_rooms r \
         JOIN coord_members mb ON mb.room_id = r.id AND mb.user_id = $2 \
         CROSS JOIN LATERAL ( \
             SELECT m.* FROM coord_messages m \
             WHERE m.room_id = r.id AND m.id > mb.read_cursor AND m.author_user_id <> $2 \
             ORDER BY m.id DESC LIMIT $5) x \
         LEFT JOIN coord_sessions s ON s.id = x.author_session_id \
         WHERE r.catalog_id = $1 AND r.archived_at IS NULL AND r.id = ANY($4) \
         ORDER BY x.room_id, x.id",
    )
    .bind(catalog_id)
    .bind(viewer.user_id)
    .bind(viewer.session_id)
    .bind(rooms)
    .bind(per_room)
    .fetch_all(db.executor())
    .await?)
}

/// Moves a user's read cursor in a room forward, never back, and never past
/// the room's newest message.
///
/// # Arguments
/// * `db` - the catalog's store.
/// * `catalog_id` - the catalog.
/// * `room_id` - the room.
/// * `user_id` - the reading user.
/// * `to` - the id of the newest message the user has read.
///
/// # Returns
/// `true` if the user is a member of the room (whether or not it moved).
///
/// # Errors
/// [`OkfError::Refused`] when the catalog is gone; [`OkfError::StoreUnavailable`]
/// or [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "coord.messages.advance_cursor"))]
pub async fn advance_cursor(
    db: &CatalogDb,
    catalog_id: i64,
    room_id: i64,
    user_id: &str,
    to: i64,
) -> Result<bool, OkfError> {
    let mut tx = db.begin().await?;
    changesets::lock_catalog(&mut tx, catalog_id).await?;
    let member = sqlx::query(
        "UPDATE coord_members m \
         SET read_cursor = GREATEST(m.read_cursor, \
             LEAST($4, COALESCE((SELECT max(id) FROM coord_messages WHERE room_id = r.id), 0))) \
         FROM coord_rooms r \
         WHERE m.room_id = r.id AND r.catalog_id = $1 AND r.id = $2 AND m.user_id = $3",
    )
    .bind(catalog_id)
    .bind(room_id)
    .bind(user_id)
    .bind(to)
    .execute(&mut tx)
    .await?
    .rows_affected();
    tx.commit().await?;
    Ok(member == 1)
}
