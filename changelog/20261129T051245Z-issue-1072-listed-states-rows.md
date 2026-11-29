# Issue #1072: test unbuildable and failing rows through concurrent listed_states

## Added
Tests only; no `src/` code outside `#[cfg(test)]` changes.
- `src/mcp/testing.rs`: `TestApp::make_unbuildable`,
  `make_load_fail_database` and `make_load_fail_busy` (ways to make a
  catalog's load end as "does not build", `Database` and `Busy`), and
  `mixed_page`, a page of healthy, unbuildable and failing catalogs.
- `src/mcp/unavailable_tests.rs`: `McpContext::listed_states` over that
  page answers one result per row in page order: the unbuildable row is
  `Ok(None)`, the failing rows keep their own errors, the others load.
- `src/http/api/catalogs.rs`: `GET /api/v1/catalogs` over the same page fails
  with the first error in page order (`Busy`, 503), not the last (`Database`,
  500); a page with an unbuildable catalog lists the rest in order.

## Notes
- A store row that no longer exists (`NotFound`) cannot stand for "a non-store
  error": the catalog cache treats it as bad stored data and the row is
  skipped, as an unbuildable one. `Busy` (a read aborted with SQLSTATE
  40001) and `Database` (a missing table) pass through the cache.
- Mutations checked red and reverted: return the last error in the HTTP
  caller; stop mapping `CatalogNotSelected` to `Ok(None)`; reverse the
  results of `listed_states`.
