# M24 Task 7: `post` and `read_room` (issue #1585)

## Added
- The `post` coordination tool: posts a message to a room the caller has joined. It checks the body (NUL, characters, the 4096-byte limit, secrets, blank), at most 10 mentions, the per-user `coord_posts` rate limit and membership, resolves mentions, and never moves the poster's read cursor.
- The `read_room` tool: reads a room from the caller's cursor, or an explicit `after` range (used to promote a room into a concept). It advances the room cursor only, never a notice watermark, and its result carries the untrusted-content notice.
- `src/coord/mentions.rs`: mention resolution (plan decision P5). A user is mentionable only with presence in the catalog or membership in the room, and every other name is refused as unknown, so a post cannot probe for accounts. A session mention must name a session `who` still lists.
- Both tools are registered: annotations (`post` is additive, `read_room` a read), openings, the tool count (61) and `docs/reference/tools.md`.

## Changed
- The plan gains a dated correction under Task 7 with the shipped argument and result shapes.

## Notes
- `read_room` with `after` may be called by any reader of the catalog, joined or not, since rooms are visible to every reader. A member's cursor moves only when the range starts at or before it, so a range read further on never marks the messages in between read.
- The poster's own and repeated mentions are dropped before the count, so the `okf.coord.mentions` counter counts real recipients.
