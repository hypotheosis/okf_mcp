# M24 Task 2: coordination config, the `coord` module, errors and metrics (issue #1580)

## Added
- `[coordination]` (`CoordinationConfig`): `enabled` (default `false`), `posts_per_minute` (30, 1-600), `max_live_rooms` (200, 1-10000), `idle_archive_after` (`"30d"`, 1d-365d) and `archived_retention` (`"90d"`, 1d-10y). It refuses unknown keys, and `Config::validate` names the dotted key of any value out of range.
- `src/coord/mod.rs`: the size and time constants and `UNTRUSTED_NOTICE`.
- `src/coord/session.rs`: `Caller` and `caller()` (plan decision P2). A credential without a user is `Forbidden`; a `session` argument must be 1-128 printable characters; the MCP session header is kept only as its digest; with neither, the call is `Refused`.
- `src/coord/text.rs`: `check_text` (NUL, length in characters, secret scan under `coordination/<field>`; it never echoes the input) and `check_room_name` (`[a-z0-9-]`, 1-64).
- `Limiter::CoordPosts` (`coord_posts`).
- Metrics `okf.coord.posts`, `okf.coord.mentions`, `okf.coord.acks` (counters, no labels, series at 0 from the first scrape) and `okf.coord.piggyback.duration` (seconds histogram), with recorders `coord_post`, `coord_ack` and `coord_piggyback`.
- `docs/operations.md`: the config rows and the four metric families.
- A "Coordination" row of three panels in `examples/grafana/okf-mcp.json` (version 6): posts, mentions and acknowledgements, and the piggyback duration heatmap and quantiles. The dashboard test requires a panel for every family.

## Changed
- `digest_token` and `session_digest` in `src/mcp/mod.rs` are `pub(crate)`.
- The closed-set series total in the metrics test is 182 (177 plus three counters and two limiter series).
- The plan's Task 2 carries a dated correction note.

## Notes
- Nothing reads `[coordination]` yet: with the table absent or `enabled = false`, behaviour is unchanged. Later tasks add the store, the tools and the gate.
- No metric label or span field holds a room, user or message text.
