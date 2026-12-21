//! `search`: concepts across the selected catalogs.

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::http::request::Parts;
use rmcp::handler::server::tool::Extension;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::CallToolResult;
use rmcp::{tool, tool_router, Json};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::catalog::CatalogState;
use crate::error::OkfError;
use crate::labels::directory::Wanted;
use crate::mcp::context::{is_broken_overlay, require_selected, ToolContext};
use crate::mcp::{blocking, reply, OkfServer};
use crate::okf::search::{search_catalogs, CatalogHit, SearchOutcome, SearchQuery};
use crate::okf::snapshot::Snapshot;
use crate::overlay::View;
use crate::store::audit::AccessKind;

/// The design's default `limit`.
const DEFAULT_LIMIT: usize = 20;

/// The most hits one call returns, whatever `limit` asks for, so a response
/// stays a reasonable size for an MCP client.
const MAX_LIMIT: usize = 200;

/// `search`'s arguments. Doc comments are the parameters' descriptions in
/// the tool's input schema (`JsonSchema` reads them).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
pub struct SearchParams {
    /// Free text, such as a question. It is normalized like the concepts
    /// are: lowercased, split at punctuation (`foo-bar` is two words), a
    /// possessive `'s` dropped, words stemmed (`cats` finds `cat`), and
    /// common English words such as `what` and `are` left out (listed in
    /// `ignored_terms`). A content term matches by substring in a concept's
    /// title or aliases, tags, description, body or path words; free text matches tags by substring.
    /// Concepts matching every content term come first; if they fill fewer
    /// than `limit` slots, concepts matching at least half of the terms fill the
    /// rest, after them, and `partial: true` says at least one hit is such a
    /// partial match. Each hit's `match` says how many
    /// terms it matched and names the unmatched ones. Empty matches every
    /// concept that passes the filters.
    pub query: String,
    /// The catalog ids to search (the `name`s from `list_catalogs`; default: this connection's selection, which may be the only catalog the key reaches; when `list_catalogs` shows an empty selection, pass `catalogs`). At most the server's `search_fanout_max` (default 25) distinct catalogs may be named; more is refused.
    pub catalogs: Option<Vec<String>>,
    /// Only concepts of this `type` (case-insensitive).
    // `type` is a Rust keyword, so the field has another name and serde
    // renames it in the JSON.
    #[serde(rename = "type")]
    pub concept_type: Option<String>,
    /// Only concepts carrying every one of these tags.
    /// These match whole tags only (case-insensitive): `infra` does not
    /// match `infrastructure`, while the same text in `query` would, by
    /// substring.
    // `default` lets a caller leave the argument out (an empty list).
    #[serde(default)]
    pub tags: Vec<String>,
    /// Only concepts with this `status` (case-insensitive; a missing status
    /// counts as `stable`).
    pub status: Option<String>,
    /// At most this many hits (default 20, at most 200; 0 returns none).
    pub limit: Option<usize>,
    /// Read through this changeset's drafts (its handle); its catalog must be one this call reads.
    pub changeset: Option<String>,
    /// Also search the text of attachments (default false). Attachment hits
    /// come back in `attachments`, apart from the concept `hits`; the
    /// concept filters (`type`, `tags`, `status`) do not apply to them. With
    /// `changeset`, attachments staged in it are searched and ones it
    /// deletes are not. `query` is read with web-search syntax here, unlike
    /// concept search: whole words only (case-insensitive, no stemming and no
    /// substrings), all of them required unless joined with `or`; `-word`
    /// excludes a word; `"two words"` needs the words together, in order.
    pub attachments: Option<bool>,
}

/// `search`'s result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct SearchResult {
    /// Best first: concepts holding the whole query in a better field
    /// first, deprecated concepts last, then catalog order, then path.
    /// Every hit has a `match` line (`3/3`, or `2/3, unmatched: called`).
    pub hits: Vec<LabeledHit>,
    /// `true` when at least one hit is a partial match (at least half the
    /// terms, not all); absent when every hit matched every content term.
    /// Partial hits come after all full ones.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub partial: bool,
    /// Common words dropped from `query` (stopwords), each once; absent when
    /// none were.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ignored_terms: Vec<String>,
    /// With no hits, why: `no concept contains any of: ...` (the catalog has
    /// nothing under those words) or `nothing reached half coverage; closest:
    /// <path> k/n (matched: <terms>; unmatched: <terms>)` (it may exist:
    /// search differently). Absent when there are hits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub miss: Option<String>,
    /// With `miss`: for each content term of `query` (as written), how many
    /// concepts passing the filters contain it, over the catalogs searched.
    /// 0 means the term occurs nowhere: swap or broaden that word. A term
    /// above 0 occurs, just not together with the others. Absent when there
    /// are hits or the query has no content terms.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub term_hits: Option<BTreeMap<String, usize>>,
    /// How many concepts matched, when `limit` cut some off; absent when
    /// `hits` holds every match.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total: Option<usize>,
    /// Catalogs left out because the `changeset` read through does not
    /// apply over their published files; every other catalog still
    /// answered. Empty when every catalog was searched.
    pub skipped: Vec<SkippedCatalog>,
    /// The ids of selected catalogs left out because the store holding them
    /// could not be reached (sorted, each once); every other catalog still
    /// answered, so retry for these. Absent when every store answered.
    // `skip_serializing_if` leaves the key out of the JSON when the list is
    // empty, as the other optional fields are.
    // `default` keeps the key optional in the output schema, as it is in the JSON.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unavailable: Vec<String>,
    /// With `attachments: true`: attachments whose text matched `query`
    /// read as web-search syntax (whole words, all required unless joined
    /// with `or`, `-word` excludes, `"a phrase"` needs the words in order;
    /// no stemming), best first, then by path, at most `limit` of them.
    /// Absent when none matched or the argument was not set.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<AttachmentHit>,
}

/// One attachment whose text matched.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct AttachmentHit {
    /// The catalog holding the attachment (id).
    pub catalog: String,
    /// The catalog's label: say this to people, pass `catalog` in calls.
    pub catalog_label: String,
    /// The attachment's path, such as `/notes/a.files/report.txt`.
    pub path: String,
    /// The concept the attachment belongs to, such as `/notes/a.md`.
    pub concept: String,
    /// The text around the match, cut to the length of a concept snippet.
    pub snippet: String,
}

/// One hit, with its catalog's label beside the catalog id.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct LabeledHit {
    /// The catalog's label: say this to people, pass `catalog` in calls.
    pub catalog_label: String,
    /// The hit and its catalog id; `flatten` writes its fields beside `catalog_label`.
    #[serde(flatten)]
    pub hit: CatalogHit,
    /// With `changeset`: this hit's snippet, title and description come
    /// from the pending entry redone on the current published text, what
    /// publish would write, because the entry was made on an older base.
    /// Absent otherwise. As `read_document`'s `replayed`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub replayed: bool,
    /// With `changeset`: publish cannot replay this stale entry, so the hit
    /// shows its stored text, built on the old base. Absent otherwise. As
    /// `read_document`'s `replay_error`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replay_error: Option<String>,
}

/// A catalog `search` left out, and why.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct SkippedCatalog {
    /// The catalog (id).
    pub catalog: String,
    /// The catalog's label: say this to people, pass `catalog` in calls.
    pub catalog_label: String,
    /// The error, as a failed call would report it (`error`, `message`
    /// and what it concerns).
    pub error: serde_json::Value,
}

/// Runs a search for the MCP tool: as [`run_with`] without plain snippets.
///
/// # Errors
/// As [`run_with`].
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn run(ctx: &ToolContext, params: SearchParams) -> Result<SearchResult, OkfError> {
    run_with(ctx, params, false).await
}

/// Runs a search.
///
/// # Arguments
/// * `ctx` - the call's context.
/// * `params` - the arguments.
/// * `plain_snippets` - also make each hit's `snippet_text`.
///
/// # Returns
/// The merged hits.
///
/// # Errors
/// A selection error ([`ToolContext::states_or_unavailable`]); as [`ToolContext::pin`] for
/// `changeset`, and [`OkfError::Refused`] if its catalog is not searched;
/// any error from [`ToolContext::view`] (a database error, `Busy`) but a
/// broken overlay. A
/// catalog whose overlay
/// does not apply ([`is_broken_overlay`]) is not an error: it is left out
/// and listed in [`SearchResult::skipped`], so one broken changeset does not
/// fail a search across every catalog. A catalog whose store cannot be
/// reached is no error either: it is listed in [`SearchResult::unavailable`]
/// and the others answer (plan P3, merging reads).
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn run_with(
    ctx: &ToolContext,
    params: SearchParams,
    plain_snippets: bool,
) -> Result<SearchResult, OkfError> {
    check_fanout(
        params.catalogs.as_deref(),
        ctx.app().config().search_fanout_max,
    )?;
    let (states, mut unavailable) = ctx
        .states_or_unavailable(params.catalogs.as_deref())
        .await?;
    let pinned = ctx.pin(params.changeset.as_deref()).await?;
    require_selected(pinned.as_ref(), &states)?;
    // A search reads every catalog before it answers: all are admitted at
    // once, or none (a refused call queues no read).
    ctx.admit_all(&states, AccessKind::Read).await?;
    let attachment_query = params
        .attachments
        .unwrap_or(false)
        .then(|| params.query.clone());
    let query = SearchQuery {
        text: params.query,
        concept_type: params.concept_type,
        tags: params.tags,
        status: params.status,
        limit: hit_limit(params.limit),
        plain_snippets,
    };
    // Each catalog's view (published, or the pinned changeset's overlay), taken
    // once here. Both hold `Arc`s (reference-counted pointers, cheap to
    // copy), so the blocking thread can own them.
    let mut views: Vec<(Arc<CatalogState>, View)> = Vec::with_capacity(states.len());
    let mut skipped = Vec::new();
    for state in states {
        match ctx.view(&state, pinned.as_ref()).await {
            Ok(view) => views.push((state, view)),
            // `if` on a match arm is a guard: the arm applies only when it
            // holds. A broken overlay is never internal, so the kind is
            // enough for the log; the caller gets the full error.
            Err(error) if is_broken_overlay(&error) => {
                tracing::warn!(catalog = %state.name(), kind = error.kind(), "search skipped a catalog");
                skipped.push(SkippedCatalog {
                    catalog: state.name().to_string(),
                    catalog_label: ctx.catalog_label(state.name()).await?,
                    error: error.to_json(),
                });
            }
            // The store went away between loading the state and reading the
            // changeset's drafts: unavailable, like one that never loaded.
            Err(OkfError::StoreUnavailable { .. }) => unavailable.push(state.name().to_string()),
            // Anything else (a database failure, `Busy`): the call fails (and
            // `tool_error` logs an internal error with its details), so the
            // agent retries.
            Err(error) => return Err(error),
        }
    }
    let searched = views.len();
    // `move` hands `views` and `query` to the closure, which runs on
    // another thread; the borrows below live only inside it.
    // The views come back with the hits: each hit's replay marks are read
    // from the view of its catalog.
    let (outcome, views) = blocking(move || {
        let outcome = {
            let catalogs: Vec<(&str, &Snapshot)> = views
                .iter()
                .map(|(state, view)| (state.name(), view.snapshot()))
                .collect();
            search_catalogs(&catalogs, &query)
        };
        (outcome, views)
    })
    .await;
    let SearchOutcome {
        hits,
        partial,
        ignored_terms,
        miss,
        term_hits,
        total,
    } = outcome;
    let mut attachment_matches = Vec::new();
    if let Some(text) = &attachment_query {
        let mut seen = Vec::with_capacity(views.len());
        for (state, _) in &views {
            seen.push(state.clone());
        }
        attachment_matches = attachment_hits(
            ctx,
            &seen,
            pinned.as_ref(),
            text,
            hit_limit(params.limit),
            &mut unavailable,
        )
        .await?;
    }
    let mut wanted = Wanted::default();
    for hit in &hits {
        wanted.catalog(&hit.catalog);
    }
    for hit in &attachment_matches {
        wanted.catalog(&hit.catalog);
    }
    let labels = ctx.labels_for(&wanted).await?;
    let hits = hits
        .into_iter()
        .map(|hit| {
            let (replayed, replay_error) = views
                .iter()
                .find(|(state, _)| state.name() == hit.catalog)
                .map_or((false, None), |(_, view)| {
                    // A hit's path has its `/`; the view's entries do not.
                    view.replay_marks(hit.hit.path.trim_start_matches('/'))
                });
            LabeledHit {
                catalog_label: labels
                    .catalog(&hit.catalog)
                    .unwrap_or(&hit.catalog)
                    .to_string(),
                hit,
                replayed,
                replay_error,
            }
        })
        .collect();
    unavailable.sort();
    unavailable.dedup();
    let miss = miss.map(|miss| {
        let left_out: Vec<&str> = skipped
            .iter()
            .map(|catalog| catalog.catalog.as_str())
            .chain(unavailable.iter().map(String::as_str))
            .collect();
        qualify_miss(miss, searched, &left_out)
    });
    let attachments = attachment_matches
        .into_iter()
        .map(|hit| AttachmentHit {
            catalog_label: labels
                .catalog(&hit.catalog)
                .unwrap_or(&hit.catalog)
                .to_string(),
            catalog: hit.catalog,
            path: hit.path,
            concept: hit.concept,
            snippet: hit.snippet,
        })
        .collect();
    Ok(SearchResult {
        hits,
        partial,
        ignored_terms,
        miss,
        term_hits,
        total,
        skipped,
        unavailable,
        attachments,
    })
}

/// Qualifies a `miss` line when some catalogs were not searched, so an
/// incomplete search never claims that nothing is kept.
///
/// # Arguments
/// * `miss` - the line [`search_catalogs`] made over the catalogs searched.
/// * `searched` - how many catalogs were searched.
/// * `left_out` - the catalogs skipped (broken overlay) or unavailable.
///
/// # Returns
/// `miss` unchanged when nothing was left out; else the line limited to the
/// searched catalogs and naming the others, or, when none was searched, a
/// line saying the search could not run.
#[tracing::instrument(level = "trace", skip_all)]
fn qualify_miss(miss: String, searched: usize, left_out: &[&str]) -> String {
    if left_out.is_empty() {
        return miss;
    }
    let names = left_out.join(", ");
    if searched == 0 {
        return format!(
            "the search could not run: no catalog was searched (not searched: {names})"
        );
    }
    format!("{miss}; this covers only the catalogs that answered (not searched: {names})")
}

/// An attachment hit before its catalog's label is known.
#[derive(Debug)]
struct RawAttachmentHit {
    catalog: String,
    path: String,
    concept: String,
    snippet: String,
    rank: f32,
}

/// Searches the text of attachments in each catalog the call reads.
///
/// The catalogs are the ones the concept search read (access was admitted
/// for all of them, and a catalog skipped for a broken overlay is not
/// among them). Each is queried in its own store, concurrently; one whose
/// store cannot be reached is added to `unavailable` and the rest answer.
///
/// # Arguments
/// * `ctx` - the call's context.
/// * `states` - the catalogs read.
/// * `pinned` - the changeset read through, if any; it applies to its own catalog only.
/// * `text` - the query.
/// * `limit` - at most this many hits overall.
/// * `unavailable` - receives the catalogs whose store cannot be reached.
///
/// # Returns
/// The hits of every catalog merged: best `ts_rank` first, then catalog
/// order, then path; at most `limit`.
///
/// # Errors
/// [`OkfError::Database`] or another store error but an unreachable store.
#[tracing::instrument(level = "debug", skip_all)]
async fn attachment_hits(
    ctx: &ToolContext,
    states: &[Arc<CatalogState>],
    pinned: Option<&crate::mcp::context::Pinned>,
    text: &str,
    limit: usize,
    unavailable: &mut Vec<String>,
) -> Result<Vec<RawAttachmentHit>, OkfError> {
    // One future per catalog; `join_all` runs them together and returns the
    // results in the same order.
    let searches = states.iter().map(|state| async move {
        let changeset_id = pinned
            .filter(|pinned| pinned.state.name() == state.name())
            .map(|pinned| pinned.row.id);
        let db = ctx.app().store_db(state.store()).await?;
        crate::store::attachment_search::search(&db, state.id(), text, changeset_id, limit).await
    });
    let results = futures_util::future::join_all(searches).await;
    let mut merged: Vec<(usize, RawAttachmentHit)> = Vec::new();
    for (order, (state, result)) in states.iter().zip(results).enumerate() {
        match result {
            Ok(matches) => merged.extend(matches.into_iter().map(|found| {
                // An attachment path is always a valid one when it was
                // stored (plan P3), so `parse` finds its concept.
                let concept = crate::attachments::manifest::AttachmentPath::parse(&found.path)
                    .map(|path| format!("/{}", path.concept()))
                    .unwrap_or_default();
                // Whitespace runs (newlines of the original text) become
                // single spaces: a snippet is one line.
                let line = found
                    .headline
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ");
                (
                    order,
                    RawAttachmentHit {
                        catalog: state.name().to_string(),
                        path: format!("/{}", found.path),
                        concept,
                        snippet: crate::okf::search::cut(&line),
                        rank: found.rank,
                    },
                )
            })),
            Err(OkfError::StoreUnavailable { .. }) => unavailable.push(state.name().to_string()),
            Err(error) => return Err(error),
        }
    }
    merged.sort_by(|(left_order, left), (right_order, right)| {
        right
            .rank
            .total_cmp(&left.rank)
            .then(left_order.cmp(right_order))
            .then_with(|| left.path.cmp(&right.path))
    });
    merged.truncate(limit);
    Ok(merged.into_iter().map(|(_, hit)| hit).collect())
}

/// Refuses a search that names more than `most` distinct catalogs (M18 spec
/// Decision 8), so one request cannot load and scan every catalog by listing
/// them. The MCP tool and `GET /search` both call it through [`run_with`].
///
/// # Arguments
/// * `named` - the `catalogs` argument; `None` names none, which the
///   selection bounds itself.
/// * `most` - `search_fanout_max`.
///
/// # Errors
/// [`OkfError::InvalidPath`] (400, naming `catalogs`) when the list holds
/// more than `most` distinct names; a name repeated counts once.
#[tracing::instrument(level = "trace", skip_all)]
pub(crate) fn check_fanout(named: Option<&[String]>, most: u32) -> Result<(), OkfError> {
    let distinct = named
        .map(|names| names.iter().collect::<std::collections::HashSet<_>>().len())
        .unwrap_or(0);
    if distinct > most as usize {
        return Err(OkfError::InvalidPath {
            path: "catalogs".to_string(),
            reason: format!("name at most {most} catalogs to search at once"),
        });
    }
    Ok(())
}

/// The number of hits a call returns at most.
///
/// # Arguments
/// * `requested` - the `limit` argument, if given.
///
/// # Returns
/// [`DEFAULT_LIMIT`] when none was given, else `requested` capped at
/// [`MAX_LIMIT`].
#[cfg_attr(
    dylint_lib = "hyp_tracing",
    allow(
        uninstrumented_fn,
        reason = "trivial accessor or conversion: returns or maps a value, a span would record nothing new"
    )
)]
fn hit_limit(requested: Option<usize>) -> usize {
    // `map_or(default, f)` is Python's `default if x is None else f(x)`.
    requested.map_or(DEFAULT_LIMIT, |limit| limit.min(MAX_LIMIT))
}

// As in `catalogs.rs`: the macro turns this block's `#[tool]` methods into a
// router named `search_router`, joined in `OkfServer::tools`.
#[tool_router(router = search_router, vis = "pub(crate)")]
impl OkfServer {
    /// The `search` tool.
    // `Parameters(params)` destructures the JSON arguments, which rmcp has
    // already deserialized into `SearchParams`. The return type is spelled
    // out (not `ToolResult<...>`) so the macro sees `Json<...>` and builds
    // the output schema.
    #[tool(
        title = "Search Concepts",
        description = "Recall what the person told you. Look up their saved notes and what \
                       you remember about them: use it when they ask what you remember about \
                       them, refer to something they told you before, or ask about their own \
                       notes. Searches the person's catalogs for what they have kept. Searches this connection's \
                       catalogs (or `catalogs`). `query` may be a question: it is lowercased, split at \
                       punctuation, stripped of a possessive `'s`, stemmed (`cats` finds `cat`) and \
                       stripped of common words such as `what` (listed in `ignored_terms`). Each \
                       remaining term must occur, as a substring, in a concept's title or aliases, \
                       tags, description, body or path words; free text matches tags by substring. \
                       The `tags` filter matches whole tags only. Concepts matching every term \
                       come first; if they fill fewer than `limit` slots, concepts matching at \
                       least half the terms fill the rest, after them, and `partial: true` says at \
                       least one hit is such a partial match. Every hit has a \
                       `match` line such as `3/3` or `2/3, unmatched: called`: read it before \
                       trusting a partial hit, since a full match may only quote your words. With no hits, `miss` says whether no concept contains \
                       any term (it probably is not kept) or none reached half coverage (it may \
                       exist: search with fewer or other words). With a miss, `term_hits` counts, per \
                       term, the concepts passing the filters in the catalogs searched: 0 means no \
                       such concept contains that word, so swap or broaden it. `total` appears when `limit` cut \
                       off matches. \
                       Returns catalog, path, match, title, description, a snippet and the \
                       concept's size (`lines` and `chars` of the whole file, as a read \
                       returns it), best first: check the size before a `get_concept`, \
                       since a large concept stays in context once read. With \
                       `changeset` (a handle from open_changeset), its catalog is searched \
                       through that changeset's drafts, and is listed in `skipped` if they \
                       cannot be applied; a hit whose concept has a stale frontmatter edit in it is \
                       shown as publish would write it (`replayed: true`), or as stored with a \
                       `replay_error` when publish cannot replay it. A catalog whose store cannot be reached is left \
                       out and listed in `unavailable`; the others still answer. With \
                       `attachments: true` it also searches the text of text attachments \
                       the call can read, and returns them in `attachments`, apart from \
                       the concept `hits`. Unlike the concept match, `query` is then read \
                       as web-search syntax over whole words (case-insensitive, no \
                       stemming, no substrings): every word is required unless joined \
                       with `or`, `-word` excludes a word, and `\"two words\"` needs them \
                       together in order.",
        annotations(
            title = "Search Concepts",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn search(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<SearchParams>,
    ) -> Result<Json<SearchResult>, CallToolResult> {
        let ctx = self.context(&parts)?;
        reply(run(&ctx, params).await)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;

    use crate::config::Config;
    use crate::mcp::testing::{
        app_with, context, open, pending_entry, principal, principal_as, store_key, PendingEdit,
    };
    use crate::store::keys::Access;

    const TAGGED: &str =
        "---\ntype: Service\ntitle: Router\ntags: [infrastructure]\n---\nRoutes.\n";

    fn params(query: &str, tags: &[&str]) -> SearchParams {
        SearchParams {
            query: query.to_string(),
            catalogs: None,
            concept_type: None,
            tags: tags.iter().map(|tag| tag.to_string()).collect(),
            status: None,
            limit: None,
            changeset: None,
            attachments: None,
        }
    }

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|name| name.to_string()).collect()
    }

    #[test]
    fn check_fanout_counts_distinct_names_against_the_cap() {
        assert!(check_fanout(None, 2).is_ok());
        assert!(check_fanout(Some(&names(&["a", "b"])), 2).is_ok());
        assert!(check_fanout(Some(&names(&["a", "a", "a", "b"])), 2).is_ok());

        let error = check_fanout(Some(&names(&["a", "b", "c"])), 2).unwrap_err();

        assert!(matches!(&error, OkfError::InvalidPath { path, .. } if path == "catalogs"));
        assert!(error.to_string().contains("at most 2"), "{error}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_tool_refuses_more_named_catalogs_than_the_cap() {
        let test = app_with(
            &[
                ("a", &[("x.md", TAGGED)]),
                ("b", &[("x.md", TAGGED)]),
                ("c", &[("x.md", TAGGED)]),
            ],
            Config {
                search_fanout_max: 2,
                ..Config::default()
            },
        )
        .await;
        let ctx = context(&test, principal(&[], Some("a")), None);
        let mut over = params("", &[]);
        over.catalogs = Some(names(&["a", "b", "c"]));
        let mut at = params("", &[]);
        at.catalogs = Some(names(&["a", "b", "a"]));

        let refused = run(&ctx, over).await.unwrap_err();
        let allowed = run(&ctx, at).await.unwrap();

        assert!(matches!(refused, OkfError::InvalidPath { .. }), "{refused}");
        assert_eq!(allowed.hits.len(), 2);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn tags_match_whole_tags_while_free_text_matches_substrings() {
        let test = app_with(&[("pg", &[("router.md", TAGGED)])], Config::default()).await;
        let ctx = context(&test, principal(&[], Some("pg")), None);

        let by_tag = run(&ctx, params("", &["infra"])).await.unwrap();
        let by_whole_tag = run(&ctx, params("", &["infrastructure"])).await.unwrap();
        let by_text = run(&ctx, params("infra", &[])).await.unwrap();

        assert!(by_tag.hits.is_empty());
        assert_eq!(by_whole_tag.hits.len(), 1);
        assert_eq!(by_text.hits.len(), 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn search_spans_the_selected_catalogs_and_names_each_hit_s_catalog() {
        let test = app_with(
            &[
                ("pg", &[("router.md", TAGGED)]),
                ("work", &[("switch.md", TAGGED)]),
            ],
            Config::default(),
        )
        .await;
        let ctx = context(&test, principal(&[], None), Some(&["work", "pg"]));

        let mut only_pg = params("routes", &[]);
        only_pg.catalogs = Some(vec!["pg".to_string()]);

        let found = run(&ctx, params("routes", &[])).await.unwrap();
        let found_in_pg = run(&ctx, only_pg).await.unwrap();

        let names = |result: &SearchResult| -> Vec<String> {
            result
                .hits
                .iter()
                .map(|hit| hit.hit.catalog.clone())
                .collect()
        };
        assert_eq!(names(&found), ["work", "pg"]);
        // The `catalogs` argument narrows the connection's catalogs.
        assert_eq!(names(&found_in_pg), ["pg"]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_catalog_whose_overlay_fails_is_skipped_and_the_others_answer() {
        let test = app_with(
            &[
                ("pg", &[("router.md", TAGGED)]),
                ("work", &[("switch.md", TAGGED)]),
            ],
            Config::default(),
        )
        .await;
        store_key(&test, "writer").await;
        let ctx = context(
            &test,
            principal_as("writer", Access::Write, &[], None),
            Some(&["pg", "work"]),
        );
        // The write target is `pg`, the first selected catalog.
        let handle = open(&ctx).await;
        // `router.md` is a published file, so a pending `router.md/x.md`
        // cannot be applied over it.
        let clash = PendingEdit {
            path: "router.md/x.md",
            text: Some("# X\n"),
            at: Utc::now(),
        };
        pending_entry(&test, &handle, &clash).await;
        let mut through = params("routes", &[]);
        through.changeset = Some(handle.clone());

        let found = run(&ctx, through).await.unwrap();

        let catalogs: Vec<&str> = found
            .hits
            .iter()
            .map(|hit| hit.hit.catalog.as_str())
            .collect();
        assert_eq!(catalogs, ["work"]);
        assert_eq!(found.skipped.len(), 1);
        assert_eq!(found.skipped[0].catalog, "pg");
        assert_eq!(found.skipped[0].error["error"], "InvalidPath");
        assert!(found.miss.is_none());
        // A query nothing answers is a miss over `work` only, and says so.
        let mut nothing = params("zebra", &[]);
        nothing.changeset = Some(handle.clone());
        let missed = run(&ctx, nothing).await.unwrap();
        let line = missed.miss.expect("a miss line");
        assert!(
            line.starts_with("no concept contains any of: zebra"),
            "{line}"
        );
        assert!(line.ends_with("(not searched: pg)"), "{line}");
        assert_eq!(
            missed.term_hits,
            Some(BTreeMap::from([("zebra".to_string(), 0)]))
        );
        assert!(found.term_hits.is_none());
        let message = found.skipped[0].error["message"].as_str().unwrap();
        assert!(
            message.contains(&format!("pending changeset {handle}")),
            "{message}"
        );
    }

    #[test]
    fn a_miss_names_the_catalogs_that_were_not_searched() {
        let line = "no concept contains any of: biscuit".to_string();

        assert_eq!(qualify_miss(line.clone(), 2, &[]), line);
        assert_eq!(
            qualify_miss(line.clone(), 1, &["pg"]),
            format!("{line}; this covers only the catalogs that answered (not searched: pg)")
        );
        let none = qualify_miss(line, 0, &["pg", "work"]);
        assert_eq!(
            none,
            "the search could not run: no catalog was searched (not searched: pg, work)"
        );
        assert!(!none.contains("no concept contains"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_database_failure_fails_the_search_instead_of_skipping() {
        let test = app_with(&[("pg", &[("router.md", TAGGED)])], Config::default()).await;
        let ctx = context(
            &test,
            principal_as("writer", Access::Write, &[], Some("pg")),
            None,
        );
        // A closed pool fails the changeset lookup, as an outage would.
        test.app.accounts().executor().close().await;
        let mut through = params("routes", &[]);
        // Handle-shaped, so the lookup reaches the closed pool: a malformed
        // handle is unknown before any SQL (issue #339).
        through.changeset = Some("0b1e6f2a-9c3d-4e5f-8a7b-123456789abc".to_string());

        let result = run(&ctx, through).await;

        assert_eq!(result.unwrap_err().kind(), "Database");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_changeset_outside_the_selected_catalogs_is_refused() {
        let test = app_with(
            &[
                ("pg", &[("router.md", TAGGED)]),
                ("work", &[("switch.md", TAGGED)]),
            ],
            Config::default(),
        )
        .await;
        store_key(&test, "writer").await;
        let ctx = context(
            &test,
            principal_as("writer", Access::Write, &[], Some("pg")),
            None,
        );
        let handle = open(&ctx).await;
        let mut in_work = params("routes", &[]);
        in_work.catalogs = Some(vec!["work".to_string()]);
        in_work.changeset = Some(handle.clone());

        let refused = run(&ctx, in_work).await.unwrap_err();

        assert_eq!(refused.kind(), "Refused");
        let message = refused.to_string();
        assert!(
            message.contains(&handle) && message.contains("\"pg\""),
            "{message}"
        );
    }

    #[test]
    fn the_limit_defaults_to_20_and_is_capped_at_200() {
        let limits = [None, Some(0), Some(5), Some(200), Some(10_000)].map(hit_limit);

        assert_eq!(limits, [20, 0, 5, 200, 200]);
    }

    #[test]
    fn the_schema_says_tags_match_whole_tags_only() {
        let tools = OkfServer::search_router().list_all();
        let tool = tools.iter().find(|tool| tool.name == "search").unwrap();

        let description = tool.description.as_deref().unwrap_or_default();
        let properties = &tool.input_schema["properties"];
        let tags = properties["tags"]["description"].as_str().unwrap();
        let query = properties["query"]["description"].as_str().unwrap();

        assert!(description.contains("whole tags only"), "{description}");
        assert!(description.contains("tags by substring"), "{description}");
        // A doc comment's line breaks stay in the description, so the
        // phrase must sit on one line of the comment to match here.
        assert!(tags.contains("whole tags only"), "{tags}");
        assert!(query.contains("tags by substring"), "{query}");
        let output = tool.output_schema.as_ref().expect("an output schema");
        assert_eq!(output["type"], "object");
        assert!(description.contains("`lines` and `chars`"), "{description}");
    }

    #[test]
    fn the_docs_describe_ranked_partial_matches_not_every_term() {
        let tools = OkfServer::search_router().list_all();
        let tool = tools.iter().find(|tool| tool.name == "search").unwrap();

        let description = tool.description.as_deref().unwrap_or_default();
        let query = tool.input_schema["properties"]["query"]["description"]
            .as_str()
            .unwrap();

        for text in [description, query] {
            assert!(!text.contains("Every term"), "{text}");
            assert!(text.contains("partial: true"), "{text}");
            assert!(text.contains("`match`"), "{text}");
        }
        assert!(description.contains("`miss`") && description.contains("`total`"));
    }

    #[test]
    fn the_output_schema_documents_each_hit_s_size() {
        let tools = OkfServer::search_router().list_all();
        let tool = tools.iter().find(|tool| tool.name == "search").unwrap();
        let output = tool.output_schema.as_ref().expect("an output schema");
        // schemars puts `LabeledHit` (with `CatalogHit` and `SearchHit` flattened in) under
        // `$defs`, and lists non-`Option` fields as required.
        let hit = &output["$defs"]["LabeledHit"];

        for field in ["lines", "chars"] {
            let property = &hit["properties"][field];
            assert_eq!(property["type"], "integer", "{field}: {property}");
            let description = property["description"].as_str().unwrap_or_default();
            assert!(description.contains("whole file"), "{field}: {description}");
            assert!(
                hit["required"].as_array().unwrap().contains(&field.into()),
                "{field}: {hit}"
            );
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_hit_read_through_a_changeset_has_the_draft_s_size() {
        let test = app_with(&[("pg", &[("router.md", TAGGED)])], Config::default()).await;
        store_key(&test, "writer").await;
        let ctx = context(
            &test,
            principal_as("writer", Access::Write, &[], Some("pg")),
            None,
        );
        let handle = open(&ctx).await;
        let draft = "---\ntype: Service\ntitle: Router\n---\nRoutes.\nAnd \u{e9}dits.\nThird.\n";
        let edit = PendingEdit {
            path: "router.md",
            text: Some(draft),
            at: Utc::now(),
        };
        pending_entry(&test, &handle, &edit).await;
        let mut through = params("routes", &[]);
        through.changeset = Some(handle);

        let published = run(&ctx, params("routes", &[])).await.unwrap();
        let drafted = run(&ctx, through).await.unwrap();

        let size =
            |result: &SearchResult| (result.hits[0].hit.hit.lines, result.hits[0].hit.hit.chars);
        assert_eq!(
            size(&published),
            (TAGGED.lines().count(), TAGGED.chars().count())
        );
        assert_eq!(size(&published), (6, 67));
        // The draft has one line more than the published file, and its `\u{e9}`
        // is two bytes but one character.
        assert_eq!(size(&drafted), (7, draft.chars().count()));
        assert_eq!((draft.chars().count(), draft.len()), (62, 63));
    }
}
