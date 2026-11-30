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
  row by a filter and touches a page of buffers), HTTP tests (walks through additions, a deleted last row and a renamed one,
  limit default and cap, bad cursors and `list`, scoped admin on every page),
  an upgrade test (migrations 0005 to 0049 over two pre-0005 keys with 2,600-character ids that tie on every column but the digest, a 12,800-character OAuth actor and name) and ui_e2e journeys for each page.
- `tests/read_worker/paged.test.mjs` (`just test-worker`): `core/paged.js` in Node
  with a fake DOM and a hand-answered `read`: a failed continuation keeps the
  rows, their cursor and a stale note and retries from the same cursor; a
  continuation overtaken by a newer first page, or answering after the page
  was left, draws nothing and leaves the cursor alone; a second click while
  one is pending sends nothing. It loads the module with main's
  `consoleModule('core/paged.js', '?doubles')` (`page.mjs`), and
  `esm-hooks.mjs` maps the `./dom.js` of a `core/` module loaded that way to
  the fake DOM.

## Changed
- `GET /keys`, `/me/keys`, `/me/grants` and `/users/{name}` answer a page
  (100 by default) instead of every row. Order and row shape are unchanged;
  `next`, `keys_next` and `codes_next` are added.
- My keys says "At least N of M keys in use" while more keys follow, and
  merges the `ceiling` of every page it has loaded.
- The key pages order by `left(name, 128)`, `left(actor, 128)`, the creation
  time, `left(id, 128)` and `md5(id)` (`keys::PAGE_PREFIX_CHARS`), and the
  indexes 0047 and 0048 hold those. The three columns are unbounded text:
  before 0005 an id was the key's name, of any length, and a whole-text
  entry would fail the migration on an older row too big for a B-tree entry.
  Every column of an entry is now bounded, and the digest keeps two long ids
  that share their first 128 characters apart. The cursor carries the cut
  values and the digest (`md-5` crate), so its size limit
  (`cursor::MAX_CURSOR_LEN`) is derived and a `next` the server gives is one
  it accepts. Normal names, actors and ids sort as before. Only a name,
  actor or id over 128 characters can move: two keys sharing the first 128
  characters of their name or actor now come by creation time and id, two
  sharing the first 128 characters of their id by its digest, and under a
  locale collation two such long values may compare by their prefixes.
- `docs/operations.md` scopes the paging guarantee: a row still at the
  position it had is never repeated or skipped, a row added after the cursor
  is shown, and a row added before it (a new code, which comes first) needs
  the listing restarted.
- `directory::parse_cursor` takes its error from `store::cursor::bad_cursor`.

## Notes
- The CLI (`okf-mcp key list`, `code list`) and the MCP tools read the
  store directly and are unchanged.
- Not paged: `GET /oauth/codes`, `GET /unassigned` and a user's entitlements.
- A scoped admin whose reach excludes most rows may read more than one page
  of index rows to fill a page; the filter is applied after the index.
