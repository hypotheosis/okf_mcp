# M24 Task 6: rooms

Issue #1584, part of the agent coordination milestone (#1578).

## Added

- Five tools in `src/mcp/coord.rs`: `list_rooms`, `create_room`,
  `join_room`, `leave_room` and `archive_room`.
  - `create_room` checks the name, topic (secret scanner included) and
    `concept_path` before anything is written, joins the creator, and answers
    a taken live name with `Refused` in its own words (the store's
    `AlreadyExists` reads like a document error).
  - `join_room` and `leave_room` act on the caller's user, so all of their
    sessions share the membership (plan P3). Joining starts a new member at
    the room's newest message.
  - `archive_room` is for the room's creator, an owner of the team that owns
    the catalog, or an admin credential; anyone else is `Forbidden`.
  - An unknown or archived room is `UnknownName { noun: "room" }`.
  - Results that carry a topic carry the untrusted-content notice.
- Tests for every refusal with its exact error variant, membership, unread
  counts after leaving and rejoining, archiving, the room limit and a key
  without a user.

## Changed

- The five tools are in `READS`, `ADDITIVE` and `DESTRUCTIVE` as plan P7
  says, and in the approved openings. 59 tools are registered.
  `docs/reference/tools.md` lists them.
- The plan's Task 6 gained a dated correction naming the argument and result
  types.

## Notes

- `concept_path` is stored and shown with a leading `/`, and a missing
  `.md` is added, as other concept tools accept a reference without it.
- `join_room`, `leave_room` and `archive_room` return small results with no
  topic, so they carry no notice.
