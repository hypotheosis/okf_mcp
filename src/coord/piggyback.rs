//! The coordination notice appended to a tool result (plan decisions P2 and
//! P6): one line saying that mentions or unread messages are waiting, by
//! name only, so an agent learns of them on its next Telekin tool call in any
//! MCP client.
//!
//! This code runs after every successful tool call when `[coordination]
//! enabled` is set, so it is built never to cost the call anything:
//!
//! * it never fails or changes the call: every error and a timeout leave the
//!   notice out (logged by kind only);
//! * it has a [`BUDGET`] of 250 ms for all the catalogs of one call, and
//!   every wait inside it is also bounded at the database (`lock_timeout` and
//!   `statement_timeout`, [`DB_WAIT`], shorter than the budget), so a stuck
//!   statement gives its connection back instead of outliving the call;
//! * it holds names only, never a message body or status text;
//! * it never creates a session, and a caller with no user or no MCP session
//!   header gets nothing and costs no query.

use std::collections::HashMap;
use std::time::Duration;

use axum::http::request::Parts;

use crate::app::App;
use crate::auth::Principal;
use crate::coord::session::Caller;
use crate::error::OkfError;
use crate::mcp::coord::name_of;
use crate::mcp::session_digest;
use crate::store::coord::mentions::{self, PendingNotice, NOTICE_NAMES_MAX};
use crate::store::users::names_by_ids;
use crate::stores::{bounded, StoreName};

/// The longest one tool call waits for its notices, all catalogs together.
pub const BUDGET: Duration = Duration::from_millis(250);

/// The database-side bound on each statement and lock wait of a notice.
/// Shorter than [`BUDGET`], so PostgreSQL gives up (and hands the
/// connection back) before the timeout drops the future.
pub const DB_WAIT: Duration = Duration::from_millis(200);

/// The most catalogs one call announces for, in resolution order.
pub const MAX_CATALOGS: usize = 3;

/// The one tool whose result gets no notice: `inbox` already returns every
/// open mention and the unread counts.
pub const SKIPPED_TOOL: &str = "inbox";

/// A catalog a tool call resolved, as the call tracker records it
/// (`note_catalog_state` in `src/mcp/mod.rs`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolved {
    /// The catalog id.
    pub id: i64,
    /// The store that holds the catalog.
    pub store: StoreName,
    /// The catalog's name, which the caller already knows (it resolved it).
    pub name: String,
}

/// Who a call's notice is for, or `None` when it is for nobody: the
/// credential has no user, or the request carries no MCP session header.
/// Such a call gets no notice and runs no query. Only the digest of the
/// header is kept ([`Caller`] never holds the raw value).
///
/// # Arguments
/// * `principal` - the authenticated credential, if the request had one.
/// * `parts` - the HTTP request's parts, if the call arrived over HTTP.
///
/// # Returns
/// A [`Caller`] with no explicit `session` (piggybacking uses only the
/// connection: P2's second and third lookups), or `None`.
#[tracing::instrument(level = "trace", skip_all)]
pub fn recipient(principal: Option<&Principal>, parts: Option<&Parts>) -> Option<Caller> {
    let user_id = principal?.user_id.clone()?;
    let transport = session_digest(parts)?;
    Some(Caller {
        user_id,
        explicit: None,
        transport: Some(transport),
    })
}

/// The notice lines for a finished tool call: one per resolved catalog that
/// has something new, at most [`MAX_CATALOGS`], in resolution order.
///
/// Never fails. A catalog whose lookup errs or runs out of [`BUDGET`] is left
/// out (and so is every catalog after the one that timed out); the time is
/// recorded in `okf.coord.piggyback.duration`.
///
/// # Arguments
/// * `app` - the application.
/// * `caller` - who the call was made by ([`recipient`]).
/// * `resolved` - the catalogs the call resolved.
///
/// # Returns
/// The lines to append, possibly none.
#[tracing::instrument(level = "debug", skip_all)]
pub async fn notices(app: &App, caller: &Caller, resolved: &[Resolved]) -> Vec<String> {
    if resolved.is_empty() {
        return Vec::new();
    }
    let started = tokio::time::Instant::now();
    let deadline = started + BUDGET;
    let mut lines = Vec::new();
    for catalog in resolved.iter().take(MAX_CATALOGS) {
        match tokio::time::timeout_at(deadline, notice(app, catalog, caller)).await {
            Ok(Ok(Some(line))) => lines.push(line),
            Ok(Ok(None)) => {}
            Ok(Err(error)) => tracing::debug!(kind = error.kind(), "coordination notice skipped"),
            Err(_elapsed) => {
                tracing::debug!(kind = "Timeout", "coordination notice skipped");
                break;
            }
        }
    }
    app.metrics().coord_piggyback(started.elapsed());
    lines
}

/// The notice for one catalog.
///
/// # Arguments
/// * `app` - the application.
/// * `catalog` - the catalog.
/// * `caller` - the recipient.
///
/// # Returns
/// The line, or `None` when the caller has no session there or nothing is new.
///
/// # Errors
/// [`OkfError::StoreUnavailable`], [`OkfError::Database`] or a bound giving
/// way ([`bounded::is_timeout`]); the caller swallows them.
#[tracing::instrument(level = "debug", skip_all)]
async fn notice(
    app: &App,
    catalog: &Resolved,
    caller: &Caller,
) -> Result<Option<String>, OkfError> {
    let db = app.store_db(&catalog.store).await?;
    let Some(pending) = mentions::pending_notice_for(&db, catalog.id, caller, DB_WAIT).await?
    else {
        return Ok(None);
    };
    let names = if pending.mention_from_users.is_empty() {
        HashMap::new()
    } else {
        let ids: Vec<&str> = pending
            .mention_from_users
            .iter()
            .map(String::as_str)
            .collect();
        // A bounded transaction, so the account connection is given back at
        // the same time as the store's.
        let mut tx = bounded::account_tx(app.accounts(), DB_WAIT).await?;
        names_by_ids(&mut *tx, &ids).await?
    };
    Ok(line(&catalog.name, &pending, &names))
}

/// The notice line, or `None` when nothing is new.
///
/// Mentions come first. It names people (by account name) and rooms, never
/// any text from a message or a status.
///
/// # Arguments
/// * `catalog` - the catalog's name.
/// * `pending` - what `pending_notice_for` counted.
/// * `names` - account names by user id; an id with no entry reads
///   `(deleted user)`.
///
/// # Returns
/// For example `Coordination (pg): 1 mention from alice in outage-review
/// (call `inbox`, then tell your user); 4 unread in 2 rooms.`
#[tracing::instrument(level = "trace", skip_all)]
pub fn line(
    catalog: &str,
    pending: &PendingNotice,
    names: &HashMap<String, String>,
) -> Option<String> {
    let mut parts = Vec::with_capacity(2);
    if pending.new_mentions > 0 {
        let mut people: Vec<String> = pending
            .mention_from_users
            .iter()
            .map(|id| name_of(names, id))
            .collect();
        people.sort();
        let plural = if pending.new_mentions == 1 { "" } else { "s" };
        parts.push(format!(
            "{count} mention{plural} from {people} in {rooms} (call `inbox`, then tell your user)",
            count = pending.new_mentions,
            people = listed(&people, pending.mention_from_users.len()),
            rooms = listed(&pending.mention_rooms, pending.mention_rooms.len()),
        ));
    }
    if pending.unread_messages > 0 {
        let rooms = if pending.unread_rooms == 1 {
            "room"
        } else {
            "rooms"
        };
        parts.push(format!(
            "{} unread in {} {rooms}",
            pending.unread_messages, pending.unread_rooms
        ));
    }
    if parts.is_empty() {
        return None;
    }
    Some(format!("Coordination ({catalog}): {}.", parts.join("; ")))
}

/// `names` joined with commas; when the store capped the list at
/// [`NOTICE_NAMES_MAX`] there may be more, which it says.
///
/// # Arguments
/// * `names` - the names to show.
/// * `returned` - how many names the store returned.
#[tracing::instrument(level = "trace", skip_all)]
fn listed(names: &[String], returned: usize) -> String {
    let mut text = names.join(", ");
    if i64::try_from(returned).is_ok_and(|count| count >= NOTICE_NAMES_MAX) {
        text.push_str(" and possibly others");
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A pending notice with the given counts and names.
    fn pending(mentions: i64, users: &[&str], rooms: &[&str], unread: i64) -> PendingNotice {
        PendingNotice {
            new_mentions: mentions,
            mention_from_users: users.iter().map(ToString::to_string).collect(),
            mention_rooms: rooms.iter().map(ToString::to_string).collect(),
            unread_messages: unread,
            unread_rooms: i64::from(unread > 0) + i64::from(unread > 3),
            max_message_id: 0,
            max_mention_id: 0,
        }
    }

    fn names(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(id, name)| (id.to_string(), name.to_string()))
            .collect()
    }

    #[test]
    fn the_line_puts_mentions_first_and_names_people_and_rooms() {
        let got = line(
            "pg",
            &pending(1, &["u1"], &["outage-review"], 4),
            &names(&[("u1", "alice")]),
        );

        assert_eq!(
            got.as_deref(),
            Some(
                "Coordination (pg): 1 mention from alice in outage-review \
                 (call `inbox`, then tell your user); 4 unread in 2 rooms."
            )
        );
    }

    #[test]
    fn the_line_pluralises_and_sorts_names() {
        let got = line(
            "pg",
            &pending(3, &["u2", "u1"], &["b-room", "a-room"], 0),
            &names(&[("u1", "bob"), ("u2", "alice")]),
        );

        assert_eq!(
            got.as_deref(),
            Some(
                "Coordination (pg): 3 mentions from alice, bob in b-room, a-room \
                 (call `inbox`, then tell your user)."
            )
        );
    }

    #[test]
    fn the_line_shows_unread_alone_and_is_none_when_nothing_is_new() {
        assert_eq!(
            line("pg", &pending(0, &[], &[], 1), &HashMap::new()).as_deref(),
            Some("Coordination (pg): 1 unread in 1 room.")
        );
        assert_eq!(line("pg", &pending(0, &[], &[], 0), &HashMap::new()), None);
    }

    #[test]
    fn a_deleted_author_reads_as_a_deleted_user_and_a_full_list_says_there_may_be_more() {
        let users: Vec<String> = (0..NOTICE_NAMES_MAX).map(|n| format!("u{n}")).collect();
        let refs: Vec<&str> = users.iter().map(String::as_str).collect();

        let got = line("pg", &pending(9, &refs, &["r"], 0), &HashMap::new()).expect("a line");

        assert!(got.contains("(deleted user)"), "{got}");
        assert!(got.contains("from (deleted user), (deleted user), (deleted user), (deleted user), (deleted user) and possibly others in r"), "{got}");
    }
}
