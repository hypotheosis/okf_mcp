# Issue #1049: untrack and ignore `.claims.json.lock`

## Cause

claims-mcp's empty lock file `.claims.json.lock` was committed by an audit
commit and was not in `.gitignore`. claims-mcp deletes and recreates the file on
every ledger write, so after an audit a worktree showed ` D .claims.json.lock`
(or `??` once recreated), and `git worktree remove` refused until the file was
restored by hand.

## Change

- `git rm --cached .claims.json.lock`: the file is no longer tracked.
- `.gitignore` lists `.claims.json.lock` so the recreated file stays invisible to
  `git status`.

`claims.json` (the ledger) stays tracked. A search of `tools/`, `docs/`,
`AGENTS.md`, `tools/agentic/lessons.md` and `tools/agentic/brief-common.md` found
no text that relies on the lock file being tracked, so no wording changed.
