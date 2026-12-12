//! Mention resolution for `post` (plan decision P5).
//!
//! A post names who it mentions as `{"user": "<name>"}` or
//! `{"session": <id>}`. This module turns those into [`MentionTarget`]s the
//! store can write, and refuses the ones that must not be accepted:
//!
//! * A user is mentionable only if they have a session in this catalog or are
//!   a member of the room. Any other name, including one that has an account
//!   but no presence here, is refused as unknown, with the same error as a
//!   name that has no account at all, so `post` cannot probe which accounts
//!   exist.
//! * A session must exist in this catalog: any identity, quiet or not, until
//!   it is deleted (issue #1618).
//! * A mention of the poster, or of the posting session, is dropped (it never
//!   notifies the author), and repeats are dropped.

use std::collections::HashSet;

use schemars::JsonSchema;
use serde::Deserialize;

use super::MAX_MENTIONS;
use crate::error::OkfError;
use crate::store::coord::messages::MentionTarget;
use crate::store::coord::{rooms, sessions};
use crate::store::users;
use crate::stores::{AccountDb, CatalogDb};

/// One mention in `post`'s arguments: exactly one of `user` and `session`.
// `Deserialize` and `JsonSchema` are derived macros: the first reads the
// field from the tool's JSON arguments, the second writes the input schema.
// `deny_unknown_fields` makes a typo (`users`) an error instead of an empty
// mention. `inline` puts the object's schema in `post`'s input schema, not
// behind a `$ref`, so the array's `items` has a direct `type` (the connector
// directory's check, `annotations.rs`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(inline)]
pub struct MentionArg {
    /// A person to notify, by user name: every session of theirs is told.
    pub user: Option<String>,
    /// One agent session to notify, by the id `who` or a message's `author_session` shows. Any session that still exists may be named, even one that has gone quiet.
    pub session: Option<i64>,
}

/// Where a mention is checked: the room and the poster.
#[derive(Debug, Clone, Copy)]
pub struct MentionScope<'a> {
    /// The catalog the post is in.
    pub catalog_id: i64,
    /// The live room the post is in.
    pub room_id: i64,
    /// The poster's user id: their own mention is dropped.
    pub poster_user_id: &'a str,
    /// The posting session's id: a mention of it is dropped.
    pub poster_session_id: i64,
}

/// Resolves a post's mentions.
///
/// # Arguments
/// * `accounts` - the account database, to turn user names into ids.
/// * `db` - the catalog's store.
/// * `scope` - the catalog, room and poster.
/// * `args` - the mentions as the caller gave them.
///
/// # Returns
/// The targets to store, without repeats and without the poster. The poster's
/// own mentions are checked first and then dropped, so a mention of yourself
/// is allowed but notifies nobody.
///
/// # Errors
/// * [`OkfError::Refused`] for more than [`MAX_MENTIONS`] mentions, for a
///   mention that names both or neither of `user` and `session`, and for a
///   session that is not live in this catalog.
/// * [`OkfError::UnknownName`] (noun `user`) for a name with no account, or
///   with no presence in the catalog and no membership in the room.
/// * [`OkfError::Database`] or [`OkfError::StoreUnavailable`].
#[tracing::instrument(level = "debug", skip_all)]
pub async fn resolve(
    accounts: &AccountDb,
    db: &CatalogDb,
    scope: &MentionScope<'_>,
    args: &[MentionArg],
) -> Result<Vec<MentionTarget>, OkfError> {
    if args.len() > MAX_MENTIONS {
        return Err(OkfError::Refused {
            reason: format!("a message may mention at most {MAX_MENTIONS} people or sessions"),
        });
    }
    let mut seen: HashSet<(String, Option<i64>)> = HashSet::with_capacity(args.len());
    let mut targets = Vec::with_capacity(args.len());
    for arg in args {
        let target = match (&arg.user, arg.session) {
            (Some(name), None) => resolve_user(accounts, db, scope, name).await?,
            (None, Some(id)) => resolve_session(db, scope, id).await?,
            _ => {
                return Err(OkfError::Refused {
                    reason: "each mention names exactly one of user and session".to_string(),
                })
            }
        };
        let own = target.user_id == scope.poster_user_id
            && target
                .session_id
                .is_none_or(|id| id == scope.poster_session_id);
        if own || !seen.insert((target.user_id.clone(), target.session_id)) {
            continue;
        }
        targets.push(target);
    }
    Ok(targets)
}

/// Resolves a user mention (P5).
///
/// # Arguments
/// * `accounts` - the account database.
/// * `db` - the catalog's store.
/// * `scope` - where the post is.
/// * `name` - the user name as given.
///
/// # Returns
/// A target for every session of the user.
///
/// # Errors
/// [`OkfError::UnknownName`] when the name has no account, or the user is
/// neither present in the catalog nor a member of the room (the same error
/// for both, so the difference cannot be probed); store errors.
#[tracing::instrument(level = "debug", skip_all)]
async fn resolve_user(
    accounts: &AccountDb,
    db: &CatalogDb,
    scope: &MentionScope<'_>,
    name: &str,
) -> Result<MentionTarget, OkfError> {
    let unknown = || OkfError::UnknownName {
        noun: "user",
        name: name.to_string(),
    };
    // Only "no such account" becomes the unknown-user answer; a database
    // failure stays a failure.
    let user_id = match users::id_by_name(accounts.executor(), name).await {
        Ok(id) => id,
        Err(OkfError::UnknownName { .. }) => return Err(unknown()),
        Err(other) => return Err(other),
    };
    let present = sessions::has_any(db, scope.catalog_id, &user_id).await?
        || rooms::cursor(db, scope.catalog_id, scope.room_id, &user_id)
            .await?
            .is_some();
    if !present {
        return Err(unknown());
    }
    Ok(MentionTarget {
        user_id,
        session_id: None,
    })
}

/// Resolves a session mention.
///
/// # Arguments
/// * `db` - the catalog's store.
/// * `scope` - where the post is.
/// * `id` - the session id.
///
/// # Returns
/// A target for that one session (carrying its user).
///
/// # Errors
/// [`OkfError::Refused`] only when no such identity exists in this catalog
/// (never had one, or deleted: its credential ended or it was idle for
/// `[coordination] identity_idle_expiry`); store errors. An identity that is
/// quiet is a valid target (issue #1618): if it stays quiet past
/// `abandoned_after`, its user's other identities are shown the mention.
#[tracing::instrument(level = "debug", skip_all)]
async fn resolve_session(
    db: &CatalogDb,
    scope: &MentionScope<'_>,
    id: i64,
) -> Result<MentionTarget, OkfError> {
    match sessions::by_id(db, scope.catalog_id, id).await? {
        Some(row) => Ok(MentionTarget {
            user_id: row.user_id,
            session_id: Some(row.id),
        }),
        None => Err(OkfError::Refused {
            reason: format!(
                "session {id} does not exist in this catalog (it may have been deleted; see who)"
            ),
        }),
    }
}
