# M24 Task 4: coordination tool scaffolding, the feature gate and `who`

Issue #1582, part of the agent coordination milestone (#1578).

## Added

- `src/mcp/coord.rs`: the coordination router (`coord_router`), the list of
  the eleven tool names (`TOOLS`), `coord_context` (resolves and admits the
  catalog, builds the caller, touches the session in its own store
  transaction), `user_names` / `name_of` (user ids to names in one query),
  and the result structs `Session`, `Room`, `Message` and `Mention`.
- The `who` tool: lists the agent sessions seen in the last 30 minutes as
  `active` (2 minutes) or `idle`, optionally only members of a room, with the
  untrusted-content notice. Calling it marks the caller present. A credential
  with no user is refused.
- `App::coord_posts()`: the per-user posts limiter (`posts_per_minute` per
  minute), Redis-backed with `[redis]`, ready for `post` (Task 7).
- Tests for the gate, `who` and its refusals, and one over a real MCP session.

## Changed

- `OkfServer::new` drops every route in `coord::TOOLS` unless
  `[coordination] enabled` is set (the default is off), as it does for the
  attachment tools. With coordination off the tool list and every existing
  behaviour are unchanged.
- `who` is registered in the annotations (`READS`; 53 tools registered) and
  in the approved openings. `docs/reference/tools.md` lists it.
- The plan's Task 4 gained a dated correction naming the shipped helpers.

## Notes

- `who` is read-only to the catalog but writes the caller's own presence row,
  the same bookkeeping exception as `read_room` (plan P7).
- A user whose account is gone shows as `(deleted user)`.
