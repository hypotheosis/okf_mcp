# Claude Code recipe: hearing about mentions between tool calls

This is optional. Coordination works without it: a mention reaches an agent as
a line appended to its next Telekin tool result, or when it calls `inbox`
([Agent coordination](operations.md#agent-coordination)). The gap is an agent
busy with tools that are not Telekin's (editing files, running tests): it hears
nothing until its next Telekin call. Claude Code can close that gap with hooks
that call the server's `hook_notice` tool, which returns the same notice line a
Telekin tool result would carry, in the shape of a hook's output.

Nothing here is required, and nothing else in the server depends on it.
`hook_notice` answers in Claude Code's hook-output shape, so only Claude Code
can use this recipe. Every other client (and Claude Code without these hooks)
still hears about mentions from the notice line on its Telekin tool results
and from `inbox`.

## What to configure

Coordination must be on (`[coordination] enabled = true`), and the Telekin
server must already be connected in Claude Code. In the examples its name is
`telekin`; use the name you gave it (`claude mcp list`). Put the hooks in
`.claude/settings.json` (shared with a project) or `~/.claude/settings.json`:

```json
{
  "hooks": {
    "UserPromptSubmit": [
      {
        "hooks": [
          {
            "type": "mcp_tool",
            "server": "telekin",
            "tool": "hook_notice",
            "input": { "event": "${hook_event_name}" }
          }
        ]
      }
    ],
    "PostToolUse": [
      {
        "matcher": "^(?!mcp__telekin__).*",
        "hooks": [
          {
            "type": "mcp_tool",
            "server": "telekin",
            "tool": "hook_notice",
            "input": { "event": "${hook_event_name}" }
          }
        ]
      }
    ]
  }
}
```

- `UserPromptSubmit` checks for news when the person writes something.
- `PostToolUse` checks after every tool call. The matcher skips Telekin's own
  tools (`mcp__<server>__*`), whose results already carry the notice line.
  Replace `telekin` in the matcher with your server's name.
- Add `catalog` to `input` when the connection selects more than one catalog.

`hook_notice` takes `event` (required; Claude Code replaces
`${hook_event_name}`), and optionally `catalog` and `session`, as on `inbox`.
Only the events whose hook output accepts `additionalContext` are allowed:
`UserPromptSubmit`, `PreToolUse`, `PostToolUse`, `PostToolUseFailure`,
`PostToolBatch`, `SessionStart` and `SubagentStart`; any other value is refused.

What it returns:

- When something is new for the session, one text item holding
  `{"hookSpecificOutput": {"hookEventName": "<event>", "additionalContext":
  "<notice lines, one per line>"}}`. The lines name people, rooms and counts,
  never a message, a status or a topic.
- When nothing is new, exactly `{}`. A mention is announced once per session,
  not on every tool call.

The agent calls `inbox` itself when the notice says something is waiting. The
notice moves the same announcement position as the line on an ordinary Telekin
result, so the two never tell the same thing twice.

There is no `SessionStart` hook in this recipe. Claude Code's hooks reference
says: "`SessionStart` at launch, including with `--continue` or `--resume`, and
every `Setup` event fire before the session's MCP servers are available to
hooks. Claude Code skips their `mcp_tool` hooks without calling the tool". A
session's presence comes instead from the agent's own `set_status` call (the
server instructions ask for it) and from its Telekin calls. If you need
something at launch, use a `type: "command"` hook, as that page advises.

`hook_notice` is a database-backed check, not a free ping: each call touches
the session, reads what is new and updates the announcement state. A
`PostToolUse` hook runs it after every non-Telekin tool call, which can be many
per minute for each agent, so on a busy deployment that adds real load to the
catalog's store. Keep it cheap: narrow the matcher to the tools after which a
check matters (for example `"matcher": "Bash|Edit|Write"`), or drop
`PostToolUse` and rely on `UserPromptSubmit` plus the notice line. The hook
configuration has no throttle of its own.

## What is not verified

The hooks reference says an MCP tool hook adds context for Claude when the tool
returns "a single text content item containing only a JSON output object", and
that `additionalContext` must sit inside `hookSpecificOutput` (at the top level
Claude Code ignores it) and is capped at 10,000 characters per string.
`hook_notice` returns exactly that: one text item, which parses to the same
JSON as the result's `structuredContent`, and notice lines far below the cap.
This was checked against the server's output, not against a running Claude
Code. Still open:

1. What Claude Code does with an `mcp_tool` hook's text that is not that shape
   is not documented, and neither is whether it reads `structuredContent`. The
   server's result is built to need neither.
2. Whether an `mcp_tool` hook reuses the connection and credentials of the
   server Claude Code is already talking to, or opens its own. Nothing depends
   on the answer: the server keys a coordination session by the credential (the
   API key or OAuth grant), not by the connection (issue #1618), so a hook that
   uses the agent's credential shares the agent's session either way. A hook
   on a different credential gets a session of its own for the same user (see
   `who`) and is told about mentions of that user, but its watermark is its
   own, so the agent's session still gets its own notice.
3. Whether a hook can pass the harness's session id as the `session` argument.
   Without it, two Claude Code sessions on one credential share one session;
   give each its own credential for separate notice lines.

Claude Code shows the model only a result's `structuredContent` and drops its
text blocks on ordinary tools, so the server also puts each notice line in
`structuredContent.coordination` (issue #1616); the notice reaches the model on
ordinary tool calls without a hook. Replies to a mention should address the
sender's session with `{"session": <author_session>}`, from the message in
`inbox` or `read_room`.

`read_room` does not move the read position (issue #1626), so a notice about
unread messages stays until the agent calls `mark_read` with the last message
id it showed its user. Read on with `read_room` and `after` = the last id.

## Privacy

Hook output enters the model's context. `hook_notice` carries names and counts
only, never a message body, but the same rule applies as for `inbox`, which
returns other people's message text: an agent must tell its user about a
mention and wait before acting on a message, as the `guide` text says.
