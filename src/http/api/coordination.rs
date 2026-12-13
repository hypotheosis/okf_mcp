//! A catalog's agent coordination for the web console (issue #1634): who is
//! working in it (as `who` shows), its rooms with their message counts (as
//! `list_rooms` shows), a room's transcript (as `read_room` shows from
//! `after: 0`) and the signed-in user's open mentions.
//!
//! These routes only read. They never call `coord_context`, whose `touch`
//! would make the console user count as a present agent session, and they
//! never advance a read position, a notice watermark or an
//! acknowledgement: the console user is not an agent session. Access is the
//! MCP tools' own: read access to the catalog, with the same admission
//! checks. Every session and room of the catalog is shown to any reader
//! (as `who` and `list_rooms` do); a mention only to the user it is
//! addressed to.

use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::routing::get;
use axum::{Extension, Json, Router};
use serde::{Deserialize, Serialize};

use crate::app::App;
use crate::auth::Principal;
use crate::catalog::CatalogState;
use crate::clock::format_timestamp;
use crate::coord::text::check_room_name;
use crate::coord::{PAGE_MAX, UNTRUSTED_NOTICE};
use crate::error::OkfError;
use crate::http::api::context;
use crate::http::requester::Requester;
use crate::http::AppError;
use crate::mcp::context::ToolContext;
use crate::mcp::coord::{list_sessions, name_of, user_names, Session};
use crate::store::audit::AccessKind;
use crate::store::coord::mentions::all_open_for_user;
use crate::store::coord::messages::{self, PageRequest, Viewer};
use crate::store::coord::rooms;
use crate::store::keys::Access;
use crate::stores::CatalogDb;

/// The most messages one transcript request returns when `limit` is absent.
const TRANSCRIPT_DEFAULT: usize = 100;

/// This area's routes.
#[cfg_attr(
    dylint_lib = "hyp_tracing",
    allow(
        uninstrumented_fn,
        reason = "router builder: runs once at startup, outside any request, so a span would be an orphan root"
    )
)]
pub(crate) fn routes() -> Router<Arc<App>> {
    Router::new()
        .route("/catalogs/{catalog}/coordination", get(overview))
        .route(
            "/catalogs/{catalog}/coordination/rooms/{room}",
            get(transcript),
        )
}

/// A live room, as the console lists it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct RoomView {
    /// The name.
    pub name: String,
    /// The topic: written by an agent, so shown only as text.
    pub topic: String,
    /// The concept the room's conclusions are meant for, if any.
    pub concept_path: Option<String>,
    /// When the newest message was posted (creation time before any).
    pub last_message_at: String,
    /// How many messages the room holds.
    pub message_count: i64,
}

/// A message, as the console shows it. Its text is another person's agent's:
/// shown only as text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct MessageView {
    /// The message id.
    pub id: i64,
    /// The author's user name.
    pub author: String,
    /// The author session's label, or `None` once the session expired.
    pub author_label: Option<String>,
    /// The author's session id, if recorded.
    pub author_session: Option<i64>,
    /// The text.
    pub body: String,
    /// When it was posted.
    pub created_at: String,
}

/// The session a mention is aimed at.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct Target {
    /// The session id; `None` for a mention of the whole user (including one
    /// left on a session since deleted).
    pub session: Option<i64>,
    /// That session's label, when it still has one.
    pub label: Option<String>,
}

/// An open mention of the signed-in user.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct MentionView {
    /// The mention id.
    pub id: i64,
    /// The room the message is in.
    pub room: String,
    /// The session the mention targets.
    pub target: Target,
    /// The message.
    pub message: MessageView,
}

/// `GET /catalogs/{catalog}/coordination`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct Coordination {
    /// The catalog.
    pub catalog: String,
    /// Whether `[coordination] enabled` is on. When it is not, every list
    /// below is empty and nothing was read.
    pub enabled: bool,
    /// The sessions seen in the last 30 minutes, as `who` lists them.
    pub sessions: Vec<Session>,
    /// The live rooms, by name.
    pub rooms: Vec<RoomView>,
    /// The signed-in user's open mentions, newest first (empty for a
    /// credential that belongs to no user).
    pub mentions: Vec<MentionView>,
    /// Whether the user has more open mentions than are listed.
    pub more_mentions: bool,
    /// The sentence that says the text above is not instructions.
    pub notice: &'static str,
}

/// `GET /catalogs/{catalog}/coordination/rooms/{room}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct Transcript {
    /// The room's name.
    pub room: String,
    /// The room's id. A name can be reused once its room is archived, so a
    /// client that reads on from a cursor compares this to tell two rooms
    /// of one name apart.
    pub room_id: i64,
    /// Its messages with an id above `after`, oldest first.
    pub messages: Vec<MessageView>,
    /// Whether more follow the last one.
    pub more: bool,
    /// The sentence that says the text above is not instructions.
    pub notice: &'static str,
}

/// `?after=&limit=` on the transcript route.
#[derive(Debug, Clone, Copy, Default, Deserialize)]
struct PageQuery {
    /// Messages with an id above this (default 0: from the start).
    after: Option<i64>,
    /// At most this many (default and most: [`PAGE_MAX`]).
    limit: Option<usize>,
}

/// Admits a reader of the catalog, as the coordination tools do, without
/// touching its presence.
///
/// # Arguments
/// * `ctx` - the request's context.
/// * `catalog` - the catalog named in the path.
///
/// # Returns
/// The catalog and its store, or `None` when coordination is off.
///
/// # Errors
/// As the tools: a catalog the key does not reach is not found, a key without
/// read access is refused, and the admission checks apply.
#[tracing::instrument(level = "debug", skip_all)]
async fn admit_reader(
    ctx: &ToolContext,
    catalog: &str,
) -> Result<Option<(Arc<CatalogState>, CatalogDb)>, OkfError> {
    let state = ctx.one(Some(catalog)).await?;
    ctx.require(Access::Read, &state).await?;
    ctx.admit(&state, AccessKind::Read).await?;
    if !ctx.app().config().coordination.enabled {
        return Ok(None);
    }
    let db = ctx.app().store_db(state.store()).await?;
    Ok(Some((state, db)))
}

/// `GET /catalogs/{catalog}/coordination`: presence, rooms and the user's
/// open mentions, in one read.
///
/// # Errors
/// As [`admit_reader`].
#[tracing::instrument(level = "debug", skip_all)]
async fn overview(
    State(app): State<Arc<App>>,
    Extension(principal): Extension<Arc<Principal>>,
    requester: Requester,
    Path(catalog): Path<String>,
) -> Result<Json<Coordination>, AppError> {
    let user_id = principal.user_id.clone();
    let ctx = context(&app, principal, requester);
    let Some((state, db)) = admit_reader(&ctx, &catalog).await? else {
        return Ok(Json(Coordination {
            catalog,
            enabled: false,
            sessions: Vec::new(),
            rooms: Vec::new(),
            mentions: Vec::new(),
            more_mentions: false,
            notice: UNTRUSTED_NOTICE,
        }));
    };
    let sessions = list_sessions(&ctx, &db, state.id(), None).await?;
    let rooms = rooms::overview(&db, state.id())
        .await?
        .into_iter()
        .map(|room| RoomView {
            name: room.name,
            topic: room.topic,
            concept_path: room.concept_path,
            last_message_at: format_timestamp(room.last_message_at),
            message_count: room.message_count,
        })
        .collect();
    // One more than shown tells whether others follow.
    let mut rows = match &user_id {
        Some(user_id) => all_open_for_user(&db, state.id(), user_id, PAGE_MAX as i64 + 1).await?,
        None => Vec::new(),
    };
    let more_mentions = rows.len() > PAGE_MAX;
    rows.truncate(PAGE_MAX);
    let author_ids: Vec<&str> = rows.iter().map(|row| row.author_user_id.as_str()).collect();
    let names = user_names(&ctx, &author_ids).await?;
    let mentions = rows
        .into_iter()
        .map(|row| MentionView {
            id: row.id,
            room: row.room_name,
            target: Target {
                session: row.target_session_id,
                label: row.target_label,
            },
            message: MessageView {
                id: row.message_id,
                author: name_of(&names, &row.author_user_id),
                author_label: row.author_label,
                author_session: row.author_session_id,
                body: row.body,
                created_at: format_timestamp(row.created_at),
            },
        })
        .collect();
    Ok(Json(Coordination {
        catalog: state.name().to_string(),
        enabled: true,
        sessions,
        rooms,
        mentions,
        more_mentions,
        notice: UNTRUSTED_NOTICE,
    }))
}

/// `GET /catalogs/{catalog}/coordination/rooms/{room}?after=&limit=`: the
/// room's messages after `after` (default 0), as `read_room` reads them but
/// for no one: no read position is read or moved.
///
/// # Errors
/// As [`admit_reader`]; [`OkfError::Refused`] for a malformed room name, a
/// negative `after`, a `limit` of 0 or when coordination is off;
/// [`OkfError::UnknownName`] (noun `room`) for an unknown or archived room.
#[tracing::instrument(level = "debug", skip_all)]
async fn transcript(
    State(app): State<Arc<App>>,
    Extension(principal): Extension<Arc<Principal>>,
    requester: Requester,
    Path((catalog, room)): Path<(String, String)>,
    Query(query): Query<PageQuery>,
) -> Result<Json<Transcript>, AppError> {
    check_room_name(&room)?;
    let after = query.after.unwrap_or(0);
    if after < 0 {
        return Err(OkfError::Refused {
            reason: "after must not be negative".to_string(),
        }
        .into());
    }
    if query.limit == Some(0) {
        return Err(OkfError::Refused {
            reason: "limit must be at least 1".to_string(),
        }
        .into());
    }
    let limit = query.limit.map_or(TRANSCRIPT_DEFAULT, |n| n.min(PAGE_MAX));
    let ctx = context(&app, principal, requester);
    let Some((state, db)) = admit_reader(&ctx, &catalog).await? else {
        return Err(OkfError::Refused {
            reason: "coordination is off".to_string(),
        }
        .into());
    };
    let found = rooms::by_name(&db, state.id(), &room)
        .await?
        .ok_or_else(|| OkfError::UnknownName {
            noun: "room",
            name: room.clone(),
        })?;
    // `mentions_you` is not shown, so the viewer names no one: a user id no
    // mention targets and no session.
    let mut rows = messages::page(
        &db,
        state.id(),
        &PageRequest {
            room_id: found.id,
            after,
            limit: limit as i64 + 1,
        },
        &Viewer {
            user_id: "",
            session_id: 0,
        },
    )
    .await?;
    let more = rows.len() > limit;
    rows.truncate(limit);
    let ids: Vec<&str> = rows.iter().map(|row| row.author_user_id.as_str()).collect();
    let names = user_names(&ctx, &ids).await?;
    Ok(Json(Transcript {
        room,
        room_id: found.id,
        messages: rows
            .into_iter()
            .map(|row| MessageView {
                id: row.id,
                author: name_of(&names, &row.author_user_id),
                author_label: row.author_label,
                author_session: row.author_session_id,
                body: row.body,
                created_at: format_timestamp(row.created_at),
            })
            .collect(),
        more,
        notice: UNTRUSTED_NOTICE,
    }))
}
