# Issue #1249: the unassigned listing and the code list stop reading every row

## Added
- Accounts migrations 0050 (`sign_in_codes_page`, every code by
  `created_at DESC, id`), 0051 (`api_keys_unassigned`, partial on
  `user_id IS NULL`) and 0052 (`sign_in_codes_unassigned`, partial on
  `user_id IS NULL`), each a `no-transaction` file built `CONCURRENTLY` with
  `IF NOT EXISTS`, and the three names in `db::CONCURRENT_INDEXES` so a failed
  build is dropped and rebuilt on the next start.
- `keys::list_unassigned` and `codes::list_unassigned`: each its own
  `WHERE user_id IS NULL` statement over the same SELECT and row mapping as
  `keys::list` and `codes::list`, so the partial indexes answer it.
- `GET /api/v1/oauth/codes?after=&limit=` answers a page with `next`, through
  the same `code_page` / `fill_page` the user's code list uses; reach is
  still checked on every code.
- Tests: a plan test for the unassigned statements (100,000 assigned keys and
  codes, no `Seq Scan`, the partial indexes used), a plan test for a page of
  every user's codes (index range, at most 101 rows, also deep in the list),
  a ui_e2e journey that the console shows the 101st code (the second page), a plan test of a scoped (reach-bound) page, for the values-known and the
  generic plan, a correctness test that the unassigned lists equal the full
  lists' unassigned rows in every state (revoked, expired, redeemed) and order, and an HTTP test that walks the code list by
  page for an every-catalog and a scoped admin.

## Changed
- `unassigned::list` no longer reads `keys::list` and `codes::list` whole and
  filters in memory. Its "a few thousand rows" comment is replaced with why no
  cap is needed: the unassigned rows are the legacy keys and codes plus one
  grant per live legacy code that is redeemed, a finite set that stops growing
  once those codes expire, are revoked or are redeemed.
- The console follows `next` on `GET /oauth/codes` until the end, so the
  sign-in code table still shows every code.
- `docs/operations.md`: the credential-listing section covers
  `GET /oauth/codes`, the reach limit, the unassigned list and the
  `CONCURRENTLY` builds.

## Notes
- Scoped key list: unchanged. `GET /keys` is already paged by #1081 over
  `api_keys_page`; a reach filter (a catalog set test across a join) has no
  index, so a scoped page narrows rows read in index order.
- Scoped code list: paged (and given an all-users index) because paging is
  the only thing that bounds it; an index cannot hold the reach test.
- Past the page size an unassigned list is not capped: its rows are the
  legacy keys and codes and the grants of redeemed legacy codes, a finite set.
