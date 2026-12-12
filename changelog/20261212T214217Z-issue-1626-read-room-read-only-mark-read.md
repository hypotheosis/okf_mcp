# Issue #1626: `read_room` is read-only; `mark_read` moves the read position

## Added
- The tool `mark_read(catalog?, session?, room, through)`: sets the caller's read position in a joined room to `GREATEST(position, LEAST(through, newest id))` (`messages::advance_cursor`), so it never moves back and never past the room's newest message. It returns `{ room, position, unread }`. It is refused for a non-member, an unknown or archived room and a negative `through`. Annotations: `readOnlyHint: false`, `destructiveHint: false`, `idempotentHint: true`, `openWorldHint: false`; Read access. It is in `coord::TOOLS`, so it is offered only with `[coordination] enabled` (twelve coordination tools, 64 registered).
- `rooms::read_state` (the store): a member's cursor and unread count in a live room, one statement.
- `annotations::IDEMPOTENT_WRITES`, the class for a tool that writes only the caller's own bookkeeping and is idempotent; `telemetry::metrics::tool_label` knows it.
- Tests: `two_default_reads_return_the_same_page_and_leave_the_cursor_alone`, `mark_read_never_moves_the_cursor_back_and_is_clamped_to_the_newest_message`, `mark_read_is_refused_for_a_non_member_a_negative_through_and_an_archived_room`, `unread_counts_in_list_rooms_and_inbox_drop_after_mark_read`, `read_room_and_mark_read_carry_the_right_annotations`, and `mark_read` in the enabled/disabled tool-list test.

## Changed
- `read_room` no longer advances the caller's cursor, so `readOnlyHint` and `idempotentHint` are true: the same call returns the same page. To read on, pass `after` = the last id returned; `more` says there is a next page. Its description, the `after` parameter, the `guide` coordination paragraph, `docs/reference/tools.md` (regenerated), `docs/operations.md`, `docs/coordination-claude-code.md` and the README say so, and to call `mark_read` through the last id shown to the user.
- Existing tests that relied on `read_room` advancing now call `mark_read` or page with `after`. `read_room_with_after_does_not_move_the_cursor_back` and `a_failed_name_lookup_leaves_the_read_cursor_where_it_was` are replaced: with no cursor write, the first is the idempotence test, and the second has nothing to protect (`mark_read` is clamped and never moves back, tested directly).
- Dated corrections in the coordination spec and plan.

## Notes
- `inbox` stays read-only: its watermarks only stop it re-announcing what it returned. Presence refreshes by coordination calls are unchanged.
- The MCPJam scenarios in `tests/mcpjam/` do not call any coordination tool, so none needed changing.
- An agent that never calls `mark_read` keeps its unread counts and notice lines until it does.
