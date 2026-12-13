# Console: show a catalog's coordination (issue #1634)

## Added
- The console's Coordination page (`#/coordination`, `#/coordination/<room>`): the presence table (the sessions `who` lists), the live rooms with message counts and linked concept, a room's transcript, and the signed-in user's open mentions (including those on quiet or deleted sessions). It polls every five seconds and stops when left; when `[coordination]` is off it says so.
- `GET /api/v1/catalogs/{catalog}/coordination` and `GET /api/v1/catalogs/{catalog}/coordination/rooms/{room}`, read-only and documented in `docs/operations.md`.
- Store reads `rooms::overview` (live rooms with message counts) and `mentions::all_open_for_user`.

## Changed
- `mcp::coord::list_sessions` is `pub(crate)` so the API reuses `who`'s listing.

## Notes
- The routes never call `coord_context`, so viewing does not touch presence, move a read position or acknowledge anything; tests compare every coordination table before and after.
- Decisions: the presence window is `who`'s 30 minutes; every catalog reader sees every session and room; mentions only to their addressee; no `/read/` version; polling, not SSE.
