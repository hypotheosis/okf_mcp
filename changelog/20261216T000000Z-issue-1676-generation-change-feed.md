# Issue #1676: generation-keyed change feed

## Added
- `GET /api/v1/catalogs/{catalog}/changes?since_generation=N&limit=&after=` and the MCP
  `changes` tool (`src/mcp/change_feed.rs`): the paths that changed in publishes after
  generation N, each once at its latest change (`update` or `delete`) with the generation of
  that change, in path order, paged by `next` / `after`. The answer carries the catalog's
  `generation` it is exact for (the same on every page) and `complete`; `complete: false`
  (no paths) tells the client to drop everything it holds.
- `store::changes::changes_since` (`src/store/changes.rs`): reads `revisions.generation`.
  A range is complete only when every generation in it left a stamped revision, so an
  attachment purge (a bump with no revision), revisions from before the stamp and a
  `since_generation` newer than the catalog are reported incomplete rather than guessed.
- Migrations `catalog/0025_revisions_generation.sql` (nullable `revisions.generation`) and
  `catalog/0026_revisions_generation_index.sql` (`revisions_catalog_generation`, built
  `CONCURRENTLY`; listed in `db::CATALOG_CONCURRENT_INDEXES`).

## Changed
- `documents::record_revision` stamps each revision with the catalog's generation plus one:
  every writer holds the catalog lock and bumps the generation in the same transaction after
  its last revision. Catalog creation stamps its starter files 0, since creation raises no
  generation.
- `docs/reference/tools.md` (regenerated), `docs/operations.md` (route row and "Following a
  catalog by generation").

## Tests
- `store::changes`: a model test over 25 random imports checks the feed after every
  generation against a model of the catalog (exact paths, ops and generations, path order,
  once per path, paged at 4); incomplete ranges (a bump with no revision, null stamps, a
  `since` past the catalog); refused page sizes; a later page keeps the first page's
  generation.
- `http::api::browse`: the route lists a publish's paths, pages, and refuses bad input; it
  refuses exactly as the history route does. `mcp::change_feed`: the tool.

## Notes
- Import, repair and publish list the paths they touched. Attachment purge does not (it
  rewrites manifests in place and writes no revision): its range is incomplete.
- Pages sort the range per request (`DISTINCT ON (path)`), so a very long range costs one
  sort per page; the first page also counts the range's generations once.
