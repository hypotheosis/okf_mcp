//! `changes`: the paths of a catalog that changed after a generation
//! (issue #1676). A client that keeps a local copy of documents reads the
//! catalog's `generation` (`list_catalogs`), and asks here which paths to
//! drop or fetch again instead of discarding its whole copy. The HTTP
//! route `GET /api/v1/catalogs/{catalog}/changes` returns the same value.

use axum::http::request::Parts;
use rmcp::handler::server::tool::Extension;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::CallToolResult;
use rmcp::{tool, tool_router, Json};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::catalog::CatalogState;
use crate::error::OkfError;
use crate::mcp::context::ToolContext;
use crate::mcp::{reply, OkfServer};
use crate::store::audit::AccessKind;
use crate::store::changes::{changes_since, ChangesCursor, CHANGES_DEFAULT, CHANGES_MAX};

/// `changes`' arguments.
#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize, JsonSchema)]
pub struct ChangesParams {
    /// The catalog id (the `name` from `list_catalogs`; default: the first selected catalog; when `list_catalogs` shows an empty selection, pass `catalog`).
    pub catalog: Option<String>,
    /// The generation you last validated against: the catalog's `generation` from `list_catalogs`, or the `generation` of an earlier `changes` read. 0 or more.
    pub since_generation: i64,
    /// At most this many paths in the page (default 200, at most 1000; 0 counts as 1).
    pub limit: Option<u32>,
    /// The previous page's `next`, to continue after it.
    pub after: Option<String>,
}

/// One path that changed after the generation asked about.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct ChangedPathView {
    /// `/`-prefixed path.
    pub path: String,
    /// `update` when the path holds a document that is new or differs from the one at `since_generation` (read it again), `delete` when it holds none now (drop your copy).
    pub op: String,
    /// The generation of the path's latest change.
    pub generation: i64,
}

/// `changes`' result, and the HTTP route's body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct Changes {
    /// The generation this answer is exact for: store it once every page is applied. Every page of one read carries the same value.
    pub generation: i64,
    /// False when the paths cannot be listed exactly (the history before the range was not kept, or a change in it, such as an attachment purge, touched an unknown set of paths): `paths` is then empty, and you must drop everything you hold for the catalog.
    pub complete: bool,
    /// The paths that changed, in path order, each once at its latest change.
    pub paths: Vec<ChangedPathView>,
    /// Pass this as `after` for the next page; absent on the last page.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(default)]
    pub next: Option<String>,
}

/// Reads one page of a catalog's change feed, for an admitted catalog.
///
/// # Arguments
/// * `ctx` - the call's context (for the catalog's store).
/// * `state` - the catalog, already admitted for reading.
/// * `since` - the generation the client last saw.
/// * `after` - the previous page's `next`.
/// * `limit` - the page size, as asked: `None` is the default.
///
/// # Returns
/// The page.
///
/// # Errors
/// [`OkfError::NotFound`] for an `after` that continues nothing;
/// [`OkfError::Refused`] for a negative `since`; [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn feed_page(
    ctx: &ToolContext,
    state: &CatalogState,
    since: i64,
    after: Option<&str>,
    limit: u32,
) -> Result<Changes, OkfError> {
    let after = after.map(ChangesCursor::parse).transpose()?;
    let page = changes_since(
        &ctx.app().store_db(state.store()).await?,
        state.id(),
        since,
        after.as_ref(),
        limit,
    )
    .await?;
    Ok(Changes {
        generation: page.generation,
        complete: page.complete,
        paths: page
            .paths
            .into_iter()
            .map(|changed| ChangedPathView {
                path: format!("/{}", changed.path),
                op: changed.op.as_str().to_string(),
                generation: changed.generation,
            })
            .collect(),
        next: page.next.as_ref().map(ChangesCursor::text),
    })
}

/// The page size of an MCP `changes` call: the default when `limit` is left
/// out, else the value clamped to 1..=[`CHANGES_MAX`].
///
/// # Arguments
/// * `limit` - the `limit` argument.
#[tracing::instrument(level = "trace", skip_all)]
pub(crate) fn page_size(limit: Option<u32>) -> u32 {
    limit.map_or(CHANGES_DEFAULT, |limit| limit.clamp(1, CHANGES_MAX))
}

/// A catalog's changes after a generation, one page.
///
/// # Arguments
/// * `ctx` - the call's context.
/// * `params` - the arguments.
///
/// # Returns
/// The page, with `next` when more follow.
///
/// # Errors
/// A selection or access error ([`ToolContext::one`],
/// [`ToolContext::admit`]); then as [`feed_page`].
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn changes(ctx: &ToolContext, params: ChangesParams) -> Result<Changes, OkfError> {
    let state = ctx.one(params.catalog.as_deref()).await?;
    ctx.admit(&state, AccessKind::Read).await?;
    feed_page(
        ctx,
        &state,
        params.since_generation,
        params.after.as_deref(),
        page_size(params.limit),
    )
    .await
}

// The router for this module's tool, joined in `OkfServer::tools`.
#[tool_router(router = feed_router, vis = "pub(crate)")]
impl OkfServer {
    /// The `changes` tool.
    #[tool(
        title = "Changes Since A Generation",
        description = "Find which notes have changed. The paths of a catalog that changed in \
                       publishes after generation `since_generation` (the `generation` `list_catalogs` \
                       shows for it, or the one an earlier `changes` call returned), each once with its \
                       latest `op` (`update`: read it again; `delete`: drop your copy) and the \
                       generation of that change, in path order. Use it to keep a copy of notes current \
                       without reading them all again. The answer is exact or says it is not: \
                       `complete` false (with no paths) means the range cannot be listed, so drop \
                       everything you hold for the catalog. Store the returned `generation` once every \
                       page is read. A page holds `limit` paths (default 200, at most 1000); pass `next` \
                       as `after` for the next page. Uses `catalog`, else the first selected catalog. \
                       Published changes only.",
        annotations(
            title = "Changes Since A Generation",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn changes(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<ChangesParams>,
    ) -> Result<Json<Changes>, CallToolResult> {
        let ctx = self.context(&parts)?;
        reply(changes(&ctx, params).await)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::mcp::testing::{app_with, context, principal};

    fn params(since_generation: i64) -> ChangesParams {
        ChangesParams {
            since_generation,
            ..ChangesParams::default()
        }
    }

    #[test]
    fn the_limit_defaults_to_200_counts_0_as_1_and_is_capped_at_1000() {
        let sizes = [None, Some(0), Some(5), Some(1000), Some(u32::MAX)].map(page_size);

        assert_eq!(sizes, [200, 1, 5, 1000, 1000]);
    }

    #[test]
    fn the_server_lists_changes_as_a_read_only_tool_with_an_object_output_schema() {
        let tools = OkfServer::tools().list_all();

        let listed = tools.iter().find(|tool| tool.name == "changes");

        let tool = listed.expect("changes is registered");
        let schema = tool.output_schema.as_ref().expect("an output schema");
        assert_eq!(schema["type"], "object");
        assert_eq!(
            tool.annotations.as_ref().and_then(|a| a.read_only_hint),
            Some(true)
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn changes_answers_for_the_first_selected_catalog_and_refuses_a_bad_cursor() {
        let test = app_with(&[("pg", &[("a.md", "# A\n")])], Config::default()).await;
        let ctx = context(&test, principal(&[], None), Some(&["pg"]));

        let all = changes(&ctx, params(0)).await.unwrap();
        let none = changes(&ctx, params(all.generation)).await.unwrap();
        let bad = ChangesParams {
            after: Some("nonsense".to_string()),
            ..params(0)
        };
        let bad = changes(&ctx, bad).await.unwrap_err();
        let negative = changes(&ctx, params(-1)).await.unwrap_err();

        assert_eq!(all.generation, 1);
        assert!(all.complete);
        let listed: Vec<_> = all
            .paths
            .iter()
            .map(|p| (p.path.as_str(), p.op.as_str()))
            .collect();
        assert!(listed.contains(&("/a.md", "update")), "{listed:?}");
        assert_eq!((none.complete, none.paths.len()), (true, 0));
        assert!(matches!(bad, OkfError::NotFound { .. }));
        assert!(matches!(negative, OkfError::Refused { .. }));
    }
}
