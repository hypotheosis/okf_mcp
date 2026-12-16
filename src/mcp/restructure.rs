//! The restructuring tools (design "Write tools", M6): `move_concept` and
//! `split_concept`, ports of `okf.py`'s `mv` and `split`, and
//! `delete_concept`. Each goes through [`crate::write::apply`], so it acts
//! on the changeset its `changeset` handle names and the write rules apply.
//! A block of its own (`restructure_router`), joined in `OkfServer::tools`.

use axum::http::request::Parts;
use rmcp::handler::server::tool::Extension;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::CallToolResult;
use rmcp::{tool, tool_router, Json};
use schemars::JsonSchema;
use serde::Deserialize;

use crate::error::OkfError;
use crate::mcp::context::ToolContext;
use crate::mcp::{reply_write, OkfServer};
use crate::okf::ops::{self, Split, DEFAULT_SPLIT_TYPE};
use crate::okf::paths::resolve_concept;
use crate::write::{apply, WriteReport};

/// `move_concept`'s arguments. Doc comments are the parameters'
/// descriptions in the tool's input schema.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
pub struct MoveConceptParams {
    /// The concept to move, `.md` optional, e.g. `/infra/ntp`.
    pub old: String,
    /// Its new path, `.md` optional, e.g. `/playbooks/ntp.md`; it must not exist.
    pub new: String,
    /// The new folder's summary in its parent's index.md (default: a TODO); for nested new folders, the innermost. Refused if the folder exists.
    pub folder_summary: Option<String>,
    /// The revision you read (`revision` from `get_concept` or `read_document`): the write is refused with a Conflict, storing nothing, unless it is still the published one and, if the changeset already has an entry for the `old` path, that entry's base. The Conflict names the path, `base_revision` (this value) and `current_revision` (the published one). Absent: no check.
    pub expected_revision: Option<i32>,
    /// The changeset to write to: the handle `open_changeset` returned.
    pub changeset: String,
}

/// `split_concept`'s arguments.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
pub struct SplitConceptParams {
    /// The concept to split, `.md` optional, e.g. `/infra/ntp`.
    pub path: String,
    /// The section: its heading text (case-insensitive) or its anchor slug, e.g. `Ports` or `ports-1`.
    pub section: String,
    /// The new concept's path, `.md` optional; it must not exist.
    pub to: String,
    /// The new concept's `type` (default: Note); a blank one is refused, as `create_concept` and `set_frontmatter` refuse it.
    // `rename`: the JSON name is `type`, a Rust keyword, so the field is `kind`.
    #[serde(rename = "type")]
    pub kind: Option<String>,
    /// The new concept's title (default: the heading, backticks dropped).
    pub title: Option<String>,
    /// A one-sentence description; also the index listing's summary and the default stub. Without it, a placeholder is written and a note says so.
    pub description: Option<String>,
    /// The paragraph left under the heading in the parent; a link to the new concept is appended unless it has one.
    pub stub: Option<String>,
    /// Ids of the parent's sources to copy (default: those the section's footnotes cite, else all of them).
    pub sources: Option<Vec<String>>,
    /// The new folder's summary in its parent's index.md (default: a TODO); for nested new folders, the innermost. Refused if the folder exists.
    pub folder_summary: Option<String>,
    /// Who wrote it, for the `generated` stamp (default: the key's actor).
    pub by: Option<String>,
    /// The changeset to write to: the handle `open_changeset` returned.
    pub changeset: String,
}

/// `delete_concept`'s arguments.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
pub struct DeleteConceptParams {
    /// The concept, `.md` optional, e.g. `/infra/ntp`.
    pub path: String,
    /// The revision you read (`revision` from `get_concept` or `read_document`): the write is refused with a Conflict, storing nothing, unless it is still the published one and, if the changeset already has an entry for this path, that entry's base. The Conflict names the path, `base_revision` (this value) and `current_revision` (the published one). Absent: no check.
    pub expected_revision: Option<i32>,
    /// The changeset to write to: the handle `open_changeset` returned.
    pub changeset: String,
}

/// Moves a concept, its listing and every link to it.
///
/// # Arguments
/// * `ctx` - the call's context.
/// * `params` - the old and new paths.
///
/// # Returns
/// The write's report: the old path (a deletion), the new one, and every
/// file whose links or listing changed.
///
/// # Errors
/// As [`apply`]; the op's [`OkfError::NotFound`] or [`OkfError::InvalidPath`]
/// (taken, reserved, machinery).
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn move_concept(
    ctx: &ToolContext,
    params: MoveConceptParams,
) -> Result<WriteReport, OkfError> {
    let MoveConceptParams {
        old,
        new,
        folder_summary,
        expected_revision,
        changeset,
    } = params;
    apply(ctx, &changeset, None, move |ws, _| {
        // Only the source path is checked: the target must not exist.
        let source = resolve_concept(ws, &old)?;
        ops::move_concept(ws, &old, &new, folder_summary.as_deref())
            .map(|outcome| outcome.expecting(&source, expected_revision))
    })
    .await
}

/// Splits a section out of a concept into a new one.
///
/// # Arguments
/// * `ctx` - the call's context.
/// * `params` - the concept, the section and the new concept.
///
/// # Returns
/// The write's report, with notes on the split.
///
/// # Errors
/// As [`apply`]; the op's refusals ([`OkfError::Refused`] for a heading it
/// cannot find or that is ambiguous, an empty section or an unknown source).
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn split_concept(
    ctx: &ToolContext,
    params: SplitConceptParams,
) -> Result<WriteReport, OkfError> {
    // Destructuring moves each field into its own variable, so the closure
    // can take the ones it needs while `changeset` and `by` stay here.
    let SplitConceptParams {
        path,
        section,
        to,
        kind,
        title,
        description,
        stub,
        sources,
        folder_summary,
        by,
        changeset,
    } = params;
    apply(ctx, &changeset, by.as_deref(), move |ws, op_ctx| {
        // `unwrap_or_default` on an `Option<Vec<_>>`: an empty list when absent.
        let sources = sources.unwrap_or_default();
        let split = Split {
            concept: &path,
            section: &section,
            to: &to,
            kind: kind.as_deref().unwrap_or(DEFAULT_SPLIT_TYPE),
            title: title.as_deref(),
            description: description.as_deref(),
            stub: stub.as_deref(),
            sources: &sources,
            folder_summary: folder_summary.as_deref(),
        };
        ops::split_concept(ws, op_ctx, &split)
    })
    .await
}

/// Deletes a concept and its listing, refused while it is linked.
///
/// # Arguments
/// * `ctx` - the call's context.
/// * `params` - the concept.
///
/// # Returns
/// The write's report: the concept (a deletion), its folder index, and
/// each `log.md` whose links to it became plain text.
///
/// # Errors
/// As [`apply`]; [`OkfError::StillLinked`] while other documents (not a
/// `log.md`) link to it or to one of its attachments;
/// [`OkfError::InvalidPath`] for a non-concept or machinery.
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn delete_concept(
    ctx: &ToolContext,
    params: DeleteConceptParams,
) -> Result<WriteReport, OkfError> {
    let DeleteConceptParams {
        path,
        expected_revision,
        changeset,
    } = params;
    apply(ctx, &changeset, None, move |ws, _| {
        let target = resolve_concept(ws, &path)?;
        ops::delete_concept(ws, &path).map(|outcome| outcome.expecting(&target, expected_revision))
    })
    .await
}

// The restructuring tools; `OkfServer::tools` joins `restructure_router()` with the rest.
#[tool_router(router = restructure_router, vis = "pub(crate)")]
impl OkfServer {
    /// The `move_concept` tool.
    #[tool(
        title = "Move Concept",
        description = "Move or rename a saved note. Move or rename a concept in the changeset \
                       `changeset` names (open one with open_changeset): its folder listing moves \
                       with it \
                       (creating folder indexes as needed) and every link to it is rewritten, \
                       keeping each link's style and anchor. Its attached files (its \
                       <stem>.files folder) move with it, bytes untouched, and links to them \
                       are rewritten too. `old` and `new` are concept paths, \
                       .md optional. Publish replays the index.md and log.md edits onto newer \
                       text; any other file it changed conflicts if someone changed it meanwhile. \
                       Optional `expected_revision` (the `old` concept's `revision` from a read): \
                       refused with a Conflict, storing nothing, unless it is still the published \
                       revision and the changeset's own entry for `old` was built on it. Write \
                       access.",
        annotations(
            title = "Move Concept",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn move_concept(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<MoveConceptParams>,
    ) -> Result<Json<WriteReport>, CallToolResult> {
        let ctx = self.context(&parts)?;
        reply_write(move_concept(&ctx, params).await)
    }

    /// The `split_concept` tool.
    #[tool(
        title = "Split Concept",
        description = "Split a long note in two. Carve a section (and its subsections) out of a concept into a new concept, \
                       in the changeset `changeset` names (open one with open_changeset); the \
                       new concept gets type, title, description, the \
                       parent's status, generated, and the sources the section's footnotes cite \
                       (or `sources`); the parent keeps the heading with a stub linking to it; \
                       links to the section follow it; it is listed in its folder's index.md. \
                       Attached files stay with the original concept; move_attachment moves one \
                       to the new concept. Returns notes on the write. Write access.",
        annotations(
            title = "Split Concept",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn split_concept(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<SplitConceptParams>,
    ) -> Result<Json<WriteReport>, CallToolResult> {
        let ctx = self.context(&parts)?;
        reply_write(split_concept(&ctx, params).await)
    }

    /// The `delete_concept` tool.
    #[tool(
        title = "Delete Concept",
        description = "Remove a note from memory. Delete a concept and its listing in its folder's index.md, in the \
                       changeset `changeset` names (open one with open_changeset). Links to it \
                       in log.md become plain text (the link text stays, the target goes), \
                       replayed at publish so concurrent log entries never conflict. Refused \
                       with StillLinked, listing each link (source, line), while any other \
                       document links to it or to one of its attached files, other index.md \
                       files included; move_concept or edit_document fixes them first. Its \
                       attached files (its <stem>.files folder) are deleted with it, as are \
                       their links in log.md; earlier revisions keep them readable in \
                       history. index.md files are never deleted. Rarely, \
                       a log entry linking the concept, published by another changeset after \
                       this delete began, makes publish refuse with a link into a deleted path; \
                       then run delete_concept again in a fresh changeset, which succeeds. Optional \
                       `expected_revision` (the concept's `revision` from a read): refused with a \
                       Conflict, storing nothing, unless it is still the published revision and \
                       the changeset's own entry for it was built on it. Write access.",
        annotations(
            title = "Delete Concept",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn delete_concept(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<DeleteConceptParams>,
    ) -> Result<Json<WriteReport>, CallToolResult> {
        let ctx = self.context(&parts)?;
        reply_write(delete_concept(&ctx, params).await)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::mcp::changesets::{
        discard, pending_changes, revert, DiscardParams, PendingParams, RevertParams,
    };
    use crate::mcp::testing::{app_with, changeset_row, open, writer, TestApp};
    use crate::mcp::writes::{edit_document, EditDocumentParams};
    use crate::store::changesets::ChangesetState;
    use crate::store::changesets::{self, EntryRow};

    const TIME: &str = "---\ntype: System\ntitle: Time\ndescription: The clock.\n---\n\
                        # Time\n\n## Ports\n\nUDP 123.\n";
    const HUB: &str = "---\ntype: Note\ntitle: Hub\ndescription: Links.\n---\n\
                       See [time](/infra/time.md#ports).\n";

    async fn pg() -> TestApp {
        app_with(
            &[(
                "pg",
                &[
                    (
                        "index.md",
                        "# PG\n\n# Sections\n\n* [Infra](/infra/index.md) - systems\n",
                    ),
                    (
                        "infra/index.md",
                        "# Infra\n\n* [Time](time.md) - the clock\n",
                    ),
                    ("infra/time.md", TIME),
                    ("hub.md", HUB),
                    ("log.md", "# Log\n"),
                ],
            )],
            Config::default(),
        )
        .await
    }

    fn move_time(handle: &str, new: &str) -> MoveConceptParams {
        MoveConceptParams {
            old: "/infra/time".to_string(),
            new: new.to_string(),
            folder_summary: None,
            expected_revision: None,
            changeset: handle.to_string(),
        }
    }

    /// The entries of the changeset `handle` names.
    async fn entries(test: &TestApp, handle: &str) -> Vec<EntryRow> {
        let row = changeset_row(test, handle).await;
        changesets::entries(test.app.main_db().await.executor(), row.id)
            .await
            .unwrap()
    }

    /// The changeset's entry for `path`.
    async fn entry(test: &TestApp, handle: &str, path: &str) -> EntryRow {
        entries(test, handle)
            .await
            .into_iter()
            .find(|entry| entry.path == path)
            .unwrap_or_else(|| panic!("no entry for {path}"))
    }

    /// The text of `path` as reads through the changeset `handle` see it.
    async fn seen(ctx: &ToolContext, handle: &str, path: &str) -> Option<String> {
        let state = ctx.app().catalog("pg").await.unwrap().unwrap();
        let pinned = ctx.pin(Some(handle)).await.unwrap();
        let view = ctx.view(&state, pinned.as_ref()).await.unwrap();
        view.snapshot().get(path).map(|doc| doc.text().to_string())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_move_stores_a_deletion_a_creation_and_a_replayable_listing() {
        let test = pg().await;
        let ctx = writer(&test, "writer-a", "pg").await;
        let handle = open(&ctx).await;

        let report = move_concept(&ctx, move_time(&handle, "/infra/clock.md"))
            .await
            .unwrap();

        assert_eq!(
            report.touched,
            [
                "/infra/time.md",
                "/infra/clock.md",
                "/hub.md",
                "/infra/index.md"
            ]
        );
        assert_eq!(report.message, "moved /infra/time.md -> /infra/clock.md");
        let old = entry(&test, &report.changeset, "infra/time.md").await;
        assert_eq!((old.content, old.base_revision), (None, Some(1)));
        let new = entry(&test, &report.changeset, "infra/clock.md").await;
        assert_eq!((new.base_revision, new.replay), (None, None));
        assert_eq!(entry(&test, &report.changeset, "hub.md").await.replay, None);
        let listing = entry(&test, &report.changeset, "infra/index.md").await;
        assert_eq!(listing.replay.expect("a relink replays")[0]["op"], "relink");
        assert_eq!(seen(&ctx, &handle, "infra/time.md").await, None);
        assert!(seen(&ctx, &handle, "hub.md")
            .await
            .unwrap()
            .contains("[time](/infra/clock.md#ports)"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_split_lists_the_new_concept_and_returns_notes() {
        let test = pg().await;
        let ctx = writer(&test, "writer-a", "pg").await;
        let handle = open(&ctx).await;

        let report = split_concept(
            &ctx,
            SplitConceptParams {
                path: "/infra/time".to_string(),
                section: "Ports".to_string(),
                to: "/infra/ports.md".to_string(),
                kind: None,
                title: None,
                description: Some("UDP ports.".to_string()),
                stub: None,
                sources: None,
                folder_summary: None,
                by: None,
                changeset: handle.clone(),
            },
        )
        .await
        .unwrap();

        assert_eq!(
            report.touched,
            [
                "/infra/time.md",
                "/infra/ports.md",
                "/hub.md",
                "/infra/index.md"
            ]
        );
        assert_eq!(report.notes.len(), 1, "{:?}", report.notes);
        assert!(report.notes[0].starts_with("note: 'Ports' is the last section"));
        let ports = seen(&ctx, &handle, "infra/ports.md").await.unwrap();
        // `type` defaulted to Note, and `by` to the key's actor.
        assert!(
            ports.starts_with("---\ntype: Note\ntitle: Ports\n"),
            "{ports}"
        );
        assert!(ports.contains("by: writer-a"), "{ports}");
        assert!(seen(&ctx, &handle, "hub.md")
            .await
            .unwrap()
            .contains("[time](/infra/ports.md)"));
        let listing = entry(&test, &report.changeset, "infra/index.md").await;
        assert_eq!(
            listing.replay.expect("a listing replays")[0]["op"],
            "list_bullet"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_blank_type_is_refused_and_nothing_is_stored() {
        let test = pg().await;
        let ctx = writer(&test, "writer-a", "pg").await;
        let handle = open(&ctx).await;

        let refused = split_concept(
            &ctx,
            SplitConceptParams {
                path: "/infra/time".to_string(),
                section: "Ports".to_string(),
                to: "/infra/ports.md".to_string(),
                kind: Some("  ".to_string()),
                title: None,
                description: None,
                stub: None,
                sources: None,
                folder_summary: None,
                by: None,
                changeset: handle.clone(),
            },
        )
        .await
        .unwrap_err();

        let body = refused.to_json();
        assert_eq!(body["error"], "Refused");
        assert_eq!(
            refused.to_string(),
            crate::okf::ops::blank_type().to_string()
        );
        assert!(entries(&test, &handle).await.is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_delete_is_refused_while_linked_then_goes_through() {
        let test = pg().await;
        let ctx = writer(&test, "writer-a", "pg").await;
        let handle = open(&ctx).await;
        let delete = || DeleteConceptParams {
            path: "/infra/time".to_string(),
            expected_revision: None,
            changeset: handle.clone(),
        };

        let refused = delete_concept(&ctx, delete()).await.unwrap_err();
        let nothing_stored = entries(&test, &handle).await.is_empty();
        edit_document(
            &ctx,
            EditDocumentParams {
                path: "/hub.md".to_string(),
                old_str: "See [time](/infra/time.md#ports).".to_string(),
                new_str: "See the time server.".to_string(),
                replace_all: false,
                expected_revision: None,
                changeset: handle.clone(),
            },
        )
        .await
        .unwrap();
        let deleted = delete_concept(&ctx, delete()).await.unwrap();

        let body = refused.to_json();
        assert_eq!(body["error"], "StillLinked");
        assert_eq!(
            body["links"],
            serde_json::json!([{"source": "/hub.md", "line": 6}])
        );
        assert!(nothing_stored, "a refused delete stores nothing");
        assert_eq!(deleted.touched, ["/infra/time.md", "/infra/index.md"]);
        let listing = entry(&test, &deleted.changeset, "infra/index.md").await;
        assert_eq!(
            listing.replay.expect("an unlist replays")[0]["op"],
            "unlist"
        );
        assert_eq!(
            seen(&ctx, &handle, "infra/index.md").await.as_deref(),
            Some("# Infra\n\n")
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_move_is_listed_reverted_and_discarded_like_any_other_edit() {
        let test = pg().await;
        let ctx = writer(&test, "writer-a", "pg").await;
        let handle = open(&ctx).await;
        let pending = || PendingParams {
            changeset: handle.clone(),
        };
        move_concept(&ctx, move_time(&handle, "/infra/clock.md"))
            .await
            .unwrap();

        let listed = pending_changes(&ctx, pending()).await.unwrap();
        revert(
            &ctx,
            RevertParams {
                path: "/infra/time.md".to_string(),
                revision: 1,
                expected_revision: None,
                changeset: handle.clone(),
            },
        )
        .await
        .unwrap();
        let reverted = pending_changes(&ctx, pending()).await.unwrap();
        let discarded = discard(
            &ctx,
            DiscardParams {
                paths: None,
                changeset: handle.clone(),
            },
        )
        .await
        .unwrap();

        let changes: Vec<(&str, &str, bool)> = listed
            .files
            .iter()
            .map(|file| (file.path.as_str(), file.change, file.replayable))
            .collect();
        assert_eq!(
            changes,
            [
                ("/hub.md", "update", false),
                ("/infra/clock.md", "create", false),
                ("/infra/index.md", "update", true),
                ("/infra/time.md", "delete", false),
            ]
        );
        // The old path is back, byte for byte the published text.
        let time = reverted
            .files
            .iter()
            .find(|file| file.path == "/infra/time.md")
            .unwrap();
        assert_eq!(
            (time.change, time.diff.as_str()),
            ("update", "No change from the published text\n")
        );
        assert_eq!((discarded.removed, discarded.closed), (4, true));
        assert_eq!(
            changeset_row(&test, &handle).await.state,
            ChangesetState::Discarded
        );
    }

    #[test]
    fn the_three_tools_are_listed_with_their_schemas() {
        let tools = OkfServer::restructure_router().list_all();
        // `&*` borrows the name (a `Cow<str>`) as a plain `&str`.
        let names: Vec<&str> = tools.iter().map(|tool| &*tool.name).collect();
        let split = tools
            .iter()
            .find(|tool| tool.name == "split_concept")
            .unwrap();
        let properties = split.input_schema["properties"].as_object().unwrap();
        let required = split.input_schema["required"].as_array().unwrap();

        assert_eq!(names.len(), 3, "{names:?}");
        // And the server's router has them (`OkfServer::tools` joins this block).
        let all = OkfServer::tools().list_all();
        assert!(all.iter().any(|tool| tool.name == "delete_concept"));
        for name in ["move_concept", "split_concept", "delete_concept"] {
            assert!(names.contains(&name), "{name} is registered");
        }
        assert!(properties.contains_key("type") && !properties.contains_key("kind"));
        assert!(properties.contains_key("sources"));
        assert_eq!(
            required
                .iter()
                .filter_map(|name| name.as_str())
                .collect::<Vec<_>>(),
            ["path", "section", "to", "changeset"]
        );
        // The catalog comes from the changeset (M8 Decision 5).
        for tool in &tools {
            let inputs = tool.input_schema["properties"].as_object().unwrap();
            assert!(
                inputs.contains_key("changeset") && !inputs.contains_key("catalog"),
                "{}",
                tool.name
            );
        }
        for tool in &tools {
            let output = tool.output_schema.as_ref().expect("an output schema");
            assert_eq!(output["type"], "object", "{}", tool.name);
            let inputs = tool.input_schema["properties"].as_object().unwrap();
            assert!(
                !inputs.keys().any(|key| key == "at" || key == "now"),
                "{}",
                tool.name
            );
        }
    }
}
