# Claude Code hook recipe: verified results, claude.ai connector names

`docs/coordination-claude-code.md`:

- **"What is not verified" is now "What was verified".** It records the
  2026-12-12 staging A/B test of the `hook_notice` hooks (0.40.4,
  Claude Code 2.1.346):
  - Without hooks, a mention posted while the agent ran only Bash calls was
    never seen.
  - With hooks, the notice arrived on the first Bash call after the post.
  - An idle mention arrived through `UserPromptSubmit` before any tool call.
  - Calls with nothing new returned `{}`, the notice was not repeated, the
    matcher skipped Telekin tools, and there were no hook errors.

  The questions that are still open are kept.
- **New "Trying it out" section:** how to load the hooks for one session
  with `--settings` and check them with the debug log.
- **claude.ai connectors:** the hook's `server` is the connector's display
  name, and the matcher uses the normalized tool prefix
  (`mcp__claude_ai_<Name>__`). A wrong server name fails silently.
- **New "Set it up with a prompt" section:** a prompt to paste into Claude
  Code. It finds the server's hook names and asks which settings file to
  use. It merges the two hooks into that file without losing what is there
  and shows the change first. It offers a CLAUDE.md note (call `set_status`
  at the start, and tell the user about mentions before acting), and says how
  to check the hooks run.
