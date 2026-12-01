# Issue 1345: restricted team catalogs, per-member access and owner management

## Added
- `member_access` on catalog creation: `POST /api/v1/catalogs` (optional,
  `none`, `read` or `write`, default `write`, 400 for anything else, 403 for a
  caller who may not set member access), `okf-mcp catalog create
  --member-access`, and a Team member access choice on the console's New
  catalog form. The row is inserted with it, so a restricted catalog is
  never visible to its team's members first; the `catalog.created` entry
  records a non-default value.
- `GET /api/v1/catalogs?restricted=true`: for a console session, also lists
  the restricted catalogs (`member_access = none`) of the shared teams the
  user owns and does not reach, marked `restricted`, with no counts,
  generation or last change. They are never loaded and no other listing,
  key, grant or MCP tool offers them. The Catalogs page asks for it and
  shows a restricted marker; the drawer manages their sharing.
- Migration 0053: the `catalogs_member_none` partial index (owner team, name
  in byte order, `COLLATE "C"`) where `member_access = 'none'`, built
  concurrently, which bounds that listing's cost.
- The owner listing merges the reached and the restricted catalogs in byte
  order. Both reads (`ceiling_page`, now served by
  `catalogs_member_reach_bytes`, and `restricted_owned_page`) order and
  page by name with `COLLATE "C"`, so a database collation that sorts a
  hyphenated name differently (`aa` before `a-b`) can no longer drop a
  catalog between pages.
- Operations guide: "Restricted catalogs", with the access table and the
  documented exceptions.

## Changed
- A self-issued key or grant no longer names a default catalog that its
  user's ceiling does not reach.
- A PATCH of a suspended team's catalog by a session that neither owns the
  team nor reaches the catalog now gets the refusal other callers who may not
  edit get (uniform refusal); owners are still told it is suspended.

## Notes
- Tests: `src/http/api/restricted_catalog_tests.rs` and two console tests in
  `tests/ui_e2e/catalogs.rs`.
