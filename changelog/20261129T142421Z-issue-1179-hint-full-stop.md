# NotFound parallel-call hint gets a full stop (issue #1179)

## Added
- `join_hint` in `src/mcp/mod.rs` and a unit test of it.

## Changed
- `tool_error_with_hint` joins the error and the hint with ". " when the message does not end in `.`, `!` or `?`, else a space. `OkfError`'s Display text is unchanged.
- The hint test asserts the exact joined text.

## Notes
- `reply_write` callers (including those routed through it by #1164) all get the fix.
