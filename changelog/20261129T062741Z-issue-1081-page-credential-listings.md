# Issue #1081: page the key and code listings

## Added
- `limit`, `after` and `next` on `GET /keys`, `GET /me/keys` and
  `GET /me/grants`, with the contract of `GET /catalogs`: default 100, at
  most 1000, unpadded base64url cursors, a malformed `after` is a 400 naming
  `after`. `GET /users/{name}` pages its keys and codes with `keys_after` /
  `codes_after`, answered by `keys_next` / `codes_next`, one shared `limit`
  and `list=keys|codes` to read one list (the way
  `GET /catalogs/{catalog}/entitlements` does).
- `store::cursor`: the keyset-cursor helpers the key and code cursors share.
- `keys::KeyCursor` / `KeyPage` and `codes::CodeCursor` / `CodePage`: keyset
  pages of `keys::list_filtered` and `codes::list_filtered`. A page is the
  next ids from an index seek to the cursor's position, joined back to the
  rows. Codes, whose order mixes directions, read two ranges (the ties after
  the id, then the older codes) and take the page from their union, so a page
  inside a large group of equal creation times does not rescan the group.
- Accounts migrations 0047 (`api_keys_page`), 0048 (`api_keys_user_page`)
  and 0049 (`sign_in_codes_user_page`), built `CONCURRENTLY`.
- `http::api::paging::fill_page`: reads store pages until the caller's own
  `manages` check leaves a full page, so reach applies on every page.
- Console: `core/paged.js` (the Catalogs page's Load more, shared), Load more
  on API keys, My keys and My grants, and for the keys and the codes in a
  user's drawer.
- Tests: store walks (ties, every limit, kind and reach filters, cursor
  parsing), query-plan tests (each page seeks the index and reads a page of rows,
  also with a generic plan, and a page deep inside a group of ties removes no
  row by a filter and touches a page of buffers), HTTP tests (walks through additions and removals,
  limit default and cap, bad cursors and `list`, scoped admin on every page),
  and ui_e2e journeys for each page.

## Changed
- `GET /keys`, `/me/keys`, `/me/grants` and `/users/{name}` answer a page
  (100 by default) instead of every row. Order and row shape are unchanged;
  `next`, `keys_next` and `codes_next` are added.
- My keys says "At least N of M keys in use" while more keys follow, and
  merges the `ceiling` of every page it has loaded.
- A key's name is at most 128 characters and its actor at most 128, enforced
  when a key is created or renamed (`keys::MAX_NAME_LEN`, `MAX_ACTOR_CHARS`).
  The key cursor carries both, so its size limit (`cursor::MAX_CURSOR_LEN`) is
  derived from them: a `next` the server gives is one it accepts. Rows an
  OAuth grant names and actors (which hold the client's host) are cut to the
  same limits (`keys::bounded_grant_name`), and a sign-in code's actor is
  checked as a key's. Rows an
  older server stored with longer values are not covered (no schema
  constraint, so existing rows are never rejected).
- `directory::parse_cursor` takes its error from `store::cursor::bad_cursor`.

## Notes
- The CLI (`okf-mcp key list`, `code list`) and the MCP tools read the
  store directly and are unchanged.
- Not paged: `GET /oauth/codes`, `GET /unassigned` and a user's entitlements.
- A scoped admin whose reach excludes most rows may read more than one page
  of index rows to fill a page; the filter is applied after the index.
