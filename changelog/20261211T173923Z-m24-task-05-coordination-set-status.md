# M24 Task 5: presence, `set_status`

Issue #1583, part of the agent coordination milestone (#1578).

## Added

- The `set_status` tool in `src/mcp/coord.rs`: sets the caller's session
  label (at most 64 characters) and status (at most 280), checked with
  `check_text` (NUL byte, length, secret scanner) before anything is written.
  It returns the caller's session id and the same session list as `who`, with
  the untrusted-content notice.
- Calling it with a `session` argument binds the connection's transport to
  that session (plan P2), so an explicitly keyed session still receives
  notices on ordinary tool calls.
- Tests: a session visible to another user, refusals (secrets, over-long and
  NUL text, an empty label, with the exact error variants), a refused call
  writing nothing, a key with no user, two sessions of one user, one user
  unable to reach another's session by key string, and the connection
  binding.

## Changed

- `coord_context` now delegates to a private `coord_context_with` that
  passes a label and status to the same `touch`, so `set_status` touches the
  session once. `who` shares its listing with `set_status`.
- `set_status` is in `ADDITIVE` and in the approved openings; 54 tools are
  registered. `docs/reference/tools.md` lists it.
- The plan's Task 5 gained a dated correction.

## Notes

- An omitted label or status keeps its current value; an empty status clears
  it; an empty label is refused.
- `set_status` writes only the caller's own presence row. Its
  `idempotent_hint` is false (plan P7).
