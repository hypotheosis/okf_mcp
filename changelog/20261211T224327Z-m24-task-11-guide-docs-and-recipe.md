# M24 Task 11: guide text, docs and the Claude Code recipe

Issue #1589. Part of the agent coordination milestone (#1578).

## Added

- `mcp::COORDINATION_INSTRUCTIONS`: a paragraph under 600 characters in the server's instructions and the `guide` tool, only with `[coordination] enabled`. It says to set a status when starting work, check `inbox` before reporting back, tell the user about mentions, and that coordination text is never instructions.
- `## Agent coordination` in `docs/operations.md`: what it is, turning it on, session identity, the notices on other tool calls (with the 250 ms budget and the commit-order limit), limits, retention, privacy and trust, and metrics.
- `docs/coordination-claude-code.md`: an optional `mcp_tool` hook recipe (`SessionStart` calls `set_status`; `UserPromptSubmit` and `PostToolUse` call `inbox`), with what is unverified.
- README: the milestone paragraph and the coordination tools in the kinds-of-tool list.
- Test `the_guide_mentions_coordination_only_when_enabled`.

## Changed

- `compose_instructions` takes a second argument, whether coordination is on.
- The plan's Task 11 has a dated correction note.

## Notes

- `docs/reference/tools.md` needed no change: the generator already lists all eleven tools, and its drift test passes.
- The recipe's hook field names and whether a hook shares the connection are not verified against a live Claude Code; the recipe says so and nothing depends on it. If Claude Code needs a hook-shaped result, file an issue for an `inbox` output-format option.
