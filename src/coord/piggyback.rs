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
//!   `statement_timeout`, reset before each statement to the time left before
//!   the deadline less a margin, see [`bounded::bound_until`]), so a stuck
//!   statement gives its connection back instead of outliving the call;
//! * it holds names only, never a message body or status text;
//! * it never creates a session, and a caller with no user gets nothing and
//!   costs no query.

use std::collections::HashMap;
use std::time::Duration;

use axum::http::request::Parts;

use crate::app::App;
use crate::auth::Principal;
use crate::coord::session::{connection_key, credential_digest, Caller};
use crate::error::OkfError;
use crate::mcp::coord::name_of;
use crate::store::coord::mentions::{self, PendingNotice, Quiet, NOTICE_NAMES_MAX};
use crate::store::keys::Access;
use crate::store::users::names_by_ids;
use crate::stores::bounded::{self, DEADLINE_MARGIN as MARGIN};
use crate::stores::StoreName;

/// The longest one tool call waits for its notices, all catalogs together.
pub const BUDGET: Duration = Duration::from_millis(250);

/// What a notice says for an author whose name could not be read.
const UNKNOWN_AUTHOR: &str = "someone";

/// The most catalogs one call announces for, in resolution order.
pub const MAX_CATALOGS: usize = 3;

/// The tools whose result gets no notice: `inbox` already returns every open
/// mention and the unread counts, and `hook_notice` computes the notice
/// itself, so a second one would add a content block to a result that must
/// hold exactly one text item (issue #1630).
pub const SKIPPED_TOOLS: [&str; 2] = ["inbox", "hook_notice"];

/// Whether `tool`'s result gets no notice ([`SKIPPED_TOOLS`]).
///
/// # Arguments
/// * `tool` - the tool's name.
#[cfg_attr(
    dylint_lib = "hyp_tracing",
    allow(
        uninstrumented_fn,
        reason = "trivial accessor or conversion: returns or maps a value, a span would record nothing new"
    )
)]
pub fn is_skipped(tool: &str) -> bool {
    SKIPPED_TOOLS.contains(&tool)
}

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
/// credential has no user, so the call gets no notice and runs no query.
/// The identity is the credential's (issue #1618): the one this connection
/// last named ([`connection_key`], the `Mcp-Session-Id` digest or, for a
/// stateless client, the credential's digest), else the credential's default
/// identity. [`Caller`] never holds the raw header or key id.
///
/// # Arguments
/// * `principal` - the authenticated credential, if the request had one.
/// * `parts` - the HTTP request's parts, if the call arrived over HTTP.
///
/// # Returns
/// A [`Caller`] with no explicit `session` (piggybacking uses only the
/// connection binding and the default identity), or `None`.
#[tracing::instrument(level = "trace", skip_all)]
pub fn recipient(principal: Option<&Principal>, parts: Option<&Parts>) -> Option<Caller> {
    let principal = principal?;
    let user_id = principal.user_id.clone()?;
    Some(Caller {
        user_id,
        credential: credential_digest(principal),
        explicit: None,
        transport: Some(connection_key(principal, parts)),
        // The piggyback never creates an identity, so it names no label.
        default_label: None,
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
/// * `principal` - the call's credential, whose content admission to each
///   catalog is checked here: a catalog the call merely resolved (a listing
///   needs no admission) is skipped, and no watermark moves for it.
/// * `resolved` - the catalogs the call resolved.
///
/// # Returns
/// The lines to append, possibly none.
#[tracing::instrument(level = "debug", skip_all)]
pub async fn notices(
    app: &App,
    caller: &Caller,
    principal: &Principal,
    resolved: &[Resolved],
) -> Vec<String> {
    if resolved.is_empty() {
        return Vec::new();
    }
    let started = tokio::time::Instant::now();
    let deadline = started + BUDGET;
    let mut lines = Vec::new();
    for catalog in resolved.iter().take(MAX_CATALOGS) {
        match tokio::time::timeout_at(deadline, notice(app, catalog, caller, principal, deadline))
            .await
        {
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
/// The store transaction advances the session's watermarks as it commits, so
/// nothing fallible follows it: author names are read afterwards on a
/// best-effort basis ([`author_names`]) and a failure there only costs the
/// names, never the announcement.
///
/// # Arguments
/// * `app` - the application.
/// * `catalog` - the catalog.
/// * `caller` - the recipient.
/// * `principal` - the call's credential.
/// * `deadline` - when the whole call's notices must be done.
///
/// # Returns
/// The line, or `None` when the caller has no session there or nothing is new.
///
/// # Errors
/// [`OkfError::StoreUnavailable`], [`OkfError::Database`] or a bound giving
/// way ([`bounded::is_timeout`]), all before anything was committed; the
/// caller swallows them.
#[tracing::instrument(level = "debug", skip_all)]
async fn notice(
    app: &App,
    catalog: &Resolved,
    caller: &Caller,
    principal: &Principal,
    deadline: tokio::time::Instant,
) -> Result<Option<String>, OkfError> {
    if !admitted(app, principal, catalog).await? {
        return Ok(None);
    }
    let db = app.store_db(&catalog.store).await?;
    let quiet = Quiet::of(app.clock().now(), &app.config().coordination);
    let Some(pending) =
        mentions::pending_notice_for(&db, catalog.id, caller, quiet, deadline).await?
    else {
        return Ok(None);
    };
    let names = if pending.mention_from_users.is_empty() {
        HashMap::new()
    } else {
        author_names(&pending.mention_from_users, deadline, |ids| async move {
            let mut tx = app.accounts().begin().await?;
            bounded::bound_until(&mut *tx, deadline, MARGIN).await?;
            let refs: Vec<&str> = ids.iter().map(String::as_str).collect();
            names_by_ids(&mut *tx, &refs).await
        })
        .await
    };
    Ok(line(&catalog.name, &pending, &names))
}

/// Whether `principal` may read `catalog`'s contents now, as every
/// coordination read decides it: reach, level, suspension and the unlock
/// ([`Principal::require_contents`]) on the directory row of this very
/// incarnation. Anything else, a refusal included, is `false`: the notice is
/// left out silently and nothing is read or advanced.
///
/// # Arguments
/// * `app` - the application.
/// * `principal` - the call's credential.
/// * `catalog` - a catalog the call resolved.
///
/// # Errors
/// [`OkfError::Database`] from the directory lookup.
#[tracing::instrument(level = "debug", skip_all)]
async fn admitted(app: &App, principal: &Principal, catalog: &Resolved) -> Result<bool, OkfError> {
    let Some(row) = app.directory().resolve(&catalog.name).await? else {
        return Ok(false);
    };
    Ok(row.id == catalog.id
        && principal
            .require_contents(Access::Read, &row, app.clock().now())
            .is_ok())
}

/// Awaits a name lookup for at most `left`; `None` when it fails or runs out.
#[tracing::instrument(level = "debug", skip_all)]
async fn read_names(
    left: Duration,
    lookup: impl std::future::Future<Output = Result<HashMap<String, String>, OkfError>>,
) -> Option<HashMap<String, String>> {
    match tokio::time::timeout(left, lookup).await {
        Ok(Ok(names)) => Some(names),
        Ok(Err(error)) => {
            tracing::debug!(kind = error.kind(), "coordination author names skipped");
            None
        }
        Err(_elapsed) => {
            tracing::debug!(kind = "Timeout", "coordination author names skipped");
            None
        }
    }
}

/// Account names for `ids`, read within `deadline` and never failing: when
/// the lookup errs, runs out of time or has no time to start, every id reads
/// as `someone`, so a notice whose watermark is already committed is still
/// delivered.
///
/// # Arguments
/// * `ids` - the author user ids.
/// * `deadline` - when the call's notices must be done.
/// * `lookup` - reads the names for the ids; it bounds its own statements by `deadline`.
#[tracing::instrument(level = "debug", skip_all)]
async fn author_names<F, Fut>(
    ids: &[String],
    deadline: tokio::time::Instant,
    lookup: F,
) -> HashMap<String, String>
where
    F: FnOnce(Vec<String>) -> Fut,
    Fut: std::future::Future<Output = Result<HashMap<String, String>, OkfError>>,
{
    let found = match bounded::time_left(deadline, MARGIN) {
        // No time to start: the lookup is not even called.
        None => None,
        Some(left) => read_names(left, lookup(ids.to_vec())).await,
    };
    found.unwrap_or_else(|| {
        ids.iter()
            .map(|id| (id.clone(), UNKNOWN_AUTHOR.to_string()))
            .collect()
    })
}

/// The notice line, or `None` when nothing is new.
///
/// Mentions come first, then the mentions left on the user's other, quiet
/// identities (issue #1618), then unread messages. It names people (by
/// account name) and rooms, never any text from a message or a status.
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
    if pending.abandoned_mentions > 0 {
        let plural = if pending.abandoned_mentions == 1 {
            ""
        } else {
            "s"
        };
        parts.push(format!(
            "{count} mention{plural} left for your other sessions (call `inbox`)",
            count = pending.abandoned_mentions,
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
            abandoned_mentions: 0,
        }
    }

    #[test]
    fn the_line_counts_mentions_left_for_the_users_other_sessions() {
        let mut one = pending(0, &[], &[], 0);
        one.abandoned_mentions = 1;
        let mut more = pending(1, &["u1"], &["outage-review"], 4);
        more.abandoned_mentions = 2;

        assert_eq!(
            line("pg", &one, &names(&[])).as_deref(),
            Some("Coordination (pg): 1 mention left for your other sessions (call `inbox`).")
        );
        assert_eq!(
            line("pg", &more, &names(&[("u1", "alice")])).as_deref(),
            Some(
                "Coordination (pg): 1 mention from alice in outage-review (call `inbox`, then \
                 tell your user); 2 mentions left for your other sessions (call `inbox`); \
                 4 unread in 2 rooms."
            )
        );
    }

    fn names(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(id, name)| (id.to_string(), name.to_string()))
            .collect()
    }

    fn later(ms: u64) -> tokio::time::Instant {
        tokio::time::Instant::now() + Duration::from_millis(ms)
    }

    #[test]
    fn the_time_left_is_the_remainder_less_the_margin_and_never_a_zero_timeout() {
        let now = tokio::time::Instant::now();

        let some = bounded::time_left(now + Duration::from_secs(10), MARGIN).expect("time");
        assert!(some > Duration::from_secs(9) && some < Duration::from_secs(10));
        assert_eq!(bounded::time_left(now + MARGIN, MARGIN), None);
        assert_eq!(bounded::time_left(now, MARGIN), None);
    }

    #[tokio::test]
    async fn a_failed_name_lookup_still_gives_a_notice_naming_no_one() {
        let ids = vec!["u1".to_string()];

        let names = author_names(&ids, later(200), |_| async {
            Err(OkfError::Busy {
                reason: "down".to_string(),
            })
        })
        .await;

        let got = line("pg", &pending(1, &["u1"], &["r"], 0), &names).expect("a line");
        assert_eq!(
            got,
            "Coordination (pg): 1 mention from someone in r (call `inbox`, then tell your user)."
        );
    }

    #[tokio::test]
    async fn a_slow_or_late_name_lookup_gives_up_before_the_deadline() {
        let ids = vec!["u1".to_string()];

        let slow = author_names(&ids, later(100), |_| async {
            tokio::time::sleep(Duration::from_secs(5)).await;
            Ok(HashMap::new())
        })
        .await;
        let late = author_names(&ids, later(20), |_| async {
            panic!("no time to start a lookup")
        })
        .await;

        assert_eq!(slow.get("u1").map(String::as_str), Some("someone"));
        assert_eq!(late.get("u1").map(String::as_str), Some("someone"));
    }

    #[tokio::test]
    async fn a_lookup_that_answers_in_time_gives_the_names() {
        let ids = vec!["u1".to_string()];

        let names = author_names(&ids, later(100), |_| async move {
            Ok(HashMap::from([("u1".to_string(), "alice".to_string())]))
        })
        .await;

        assert_eq!(names.get("u1").map(String::as_str), Some("alice"));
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
