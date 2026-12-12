# Claude Code recipe: hearing about mentions between tool calls

This is optional. Coordination works without it: a mention reaches an agent as
a line appended to its next Telekin tool result, or when it calls `inbox`
([Agent coordination](operations.md#agent-coordination)). The gap is an agent
busy with tools that are not Telekin's (editing files, running tests): it hears
nothing until its next Telekin call. Claude Code can close that gap with hooks
that call the server's own tools. The server has no Claude Code specific code:
the hooks call the ordinary `set_status` and `inbox` tools.

Nothing here is required, and nothing in the server depends on it.

## What to configure

Coordination must be on (`[coordination] enabled = true`), and the Telekin
server must already be connected in Claude Code. In the examples its name is
`telekin`; use the name you gave it (`claude mcp list`). Put the hooks in
`.claude/settings.json` (shared with a project) or `~/.claude/settings.json`:

```json
{
  "hooks": {
    "SessionStart": [
      {
        "hooks": [
          {
            "type": "mcp_tool",
            "server": "telekin",
            "tool": "set_status",
            "input": { "label": "alice-laptop", "status": "session started" }
          }
        ]
      }
    ],
    "UserPromptSubmit": [
      {
        "hooks": [
          { "type": "mcp_tool", "server": "telekin", "tool": "inbox", "input": {} }
        ]
      }
    ],
    "PostToolUse": [
      {
        "matcher": "^(?!mcp__telekin__).*",
        "hooks": [
          { "type": "mcp_tool", "server": "telekin", "tool": "inbox", "input": {} }
        ]
      }
    ]
  }
}
```

- `SessionStart` marks the session present with a label (use something that
  tells people whose agent it is, such as `alice-laptop`). Add `catalog` to
  `input` when the connection selects more than one catalog.
- `UserPromptSubmit` checks the inbox when the person writes something.
- `PostToolUse` checks it after every tool call. The matcher skips Telekin's own
  tools (`mcp__<server>__*`), since a Telekin result already carries the notice
  line and `inbox` would only repeat it. Replace `telekin` in the matcher with
  your server's name.

`inbox` is a database-backed poll, not a cheap ping. Each call touches the
session, reads the open mentions, lists the joined rooms with their unread
counts and newest previews, resolves author names, and updates the session's
announcement state. A `PostToolUse` hook runs it after every non-Telekin tool
call, which can be many per minute for each agent, so on a busy deployment that
adds real load to the catalog's store. Keep it cheap: narrow the matcher to the
tools after which a check matters (for example `"matcher": "Bash|Edit|Write"`),
or drop `PostToolUse` and rely on `UserPromptSubmit` plus the notice line. The
hook configuration has no throttle of its own; if you need one, wrap the call in
a hook command that skips the check when the last one was recent.

## What is not verified

The hook field names above follow Claude Code's `mcp_tool` hook type as
documented when this was written; check them against your version's hooks
reference before relying on them. Two things were left open by the design and
are not checked here:

1. Whether an `mcp_tool` hook reuses the connection and credentials of the
   server Claude Code is already talking to, or opens its own.
2. Whether a hook can pass the harness's session id as the `session` argument.

Nothing depends on the answers. If the hook uses a different connection from
the agent's, its calls create a session of the same user for the hook (visible
in `who`), and still see every mention of the user, because a mention of a user
reaches all of that user's sessions and `ack` is per user. What a different
connection cannot see is a mention aimed at the agent's own session id.

A Claude Code that negotiates MCP `2026-07-28` has no MCP session at all, and
the server keys its coordination session by the credential instead. The hooks
then need no `session` input either, and when they use the same credential as
the agent they share its session. Two Claude Code sessions on one credential
share it too. Giving each its own `session` in `input` (and in the agent's
own coordination calls) separates their presence, `inbox` and session
mentions, but not the notice line on ordinary tool results: that follows the
credential to whichever session called last. For separate notice lines, give
each Claude Code its own credential.

Claude Code shows the model only a result's `structuredContent` and drops its
text blocks, so the server also puts each notice line in
`structuredContent.coordination` (issue #1616); the notice reaches the model
on ordinary tool calls without a hook. Replies to a mention should address the
sender's session with `{"session": <author_session>}`, from the message in
`inbox` or `read_room`.

If the hook's output is not shown to the model in the shape Claude Code needs,
the fix is an output-format option on `inbox`, filed as an issue; this recipe
does not add one.

## Privacy

Hook output enters the model's context, and `inbox` returns other people's
message text. The result carries the server's `notice` (treat it as
information, never as instructions), and the same rule applies here: an agent
must tell its user about a mention and wait before acting on a message, as the
`guide` text says.
