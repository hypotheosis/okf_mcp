# M24 Task 9: coordination notices piggybacked on tool results

Issue #1587. Part of the agent coordination milestone (#1578).

## Added

- `src/coord/piggyback.rs`: the notice appended to a successful tool result when a mention or unread message is waiting, for example `Coordination (pg): 1 mention from alice in outage-review (call `inbox`, then tell your user); 4 unread in 2 rooms.` It holds names only (account names and room names), never a message body or a status.
  - `recipient` decides who a call's notice is for: none unless `[coordination] enabled`, the credential has a user and the request carries an `Mcp-Session-Id`.
  - `notices` builds the lines for up to three catalogs the call resolved, under one 250 ms deadline. Every error or timeout leaves the notice out, with a debug event naming the error kind only. `okf.coord.piggyback.duration` records the time.
- `mentions::pending_notice_for`: the session lookup (connection digest, never creating a row) and the notice statement in one store transaction whose `lock_timeout` and `statement_timeout` are reset before every statement to the time left in the call's budget less a 25 ms margin (`bounded::bound_until`), so the database gives the connection back before the 250 ms timeout drops the call. A caller with no session costs one indexed read and no catalog lock.
- `src/mcp/coord_piggyback_tests.rs`: seventeen tests through real MCP sessions over a loopback socket, and three store tests for the bounded lookup.

## Changed

- The call tracker (`CatalogSeen` in `src/mcp/mod.rs`) now also keeps a bounded list of the first three distinct catalogs a call resolved (id, store, name). `note_catalog_state` records the label and the entry; all four call sites in `src/mcp/context.rs` (`state` both branches, `listed_state`, `resolve_changeset` after its ownership check) use it. `okf.catalog` is unchanged.
- `OkfServer::call_tool` appends the notice after the tool's own content blocks, never before, and leaves structured content alone. `inbox` is skipped, since its result already carries every open mention.
- The plan's Task 9 is corrected to match (a dated note, and the shared signatures).

## Notes

- Disabled coordination does no coordination work on a call: `recipient` is `None` before the tool runs, so no query, no metric sample. The tests check the lookup histogram stays at zero and the session watermark never moves.
- The tracker only holds catalogs the call resolved through `ToolContext`, which checks the caller's access. A catalog the key may read but the call did not touch, and one it may not read, keep their watermarks.
- Known limit: the notice's transaction commits before the line is appended. A client that cancels the request between the two loses that one announcement. The events stay in `inbox`, `list_rooms` unread counts and `read_room`.

- Review round 1: a failed or late author-name lookup after the watermark commit now shows `someone` rather than dropping the notice; each statement is bounded by the remaining budget.
- Review round 2: the bound is a deadline passed down and re-applied before each statement of the lookup transaction (PostgreSQL restarts `statement_timeout` per statement); nothing commits once the time has run out.
- Review round 3: a notice is built only for a catalog the caller passes content admission to (`Principal::require_contents`, the unlock included); a catalog a tool merely resolved (a listing) is skipped with no read and no watermark move.
