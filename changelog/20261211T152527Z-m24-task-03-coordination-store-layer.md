# M24 Task 3: the coordination store layer

Issue #1581, part of epic #1578 (agent coordination). Plan: `docs/superpowers/plans/2026-12-11-okf-mcp-agent-coordination.md`, Task 3.

## Added

- `src/store/coord/` with the SQL the coordination tools need, over the `coord_*` tables of migration 0020:
  - `sessions`: `touch`, `find` (P2 order, never creates), `live`, `by_id`, `has_any`, `prune`.
  - `rooms`: `create` (catalog lock, then a per-catalog advisory lock before the live-room count), `list`, `by_name`, `cursor`, `archive`, `join`, `leave`, `auto_archive`, `purge_archived`.
  - `messages`: `insert` (message, mentions and the room's `last_message_at` in one transaction), `page`, `advance_cursor`.
  - `mentions`: `open_for`, `ack`, `ack_all`, `advance_noticed` (the conditional watermark update) and `pending_notice` (the piggyback query: P6 eligibility, one statement, watermarks advanced in the same statement).
- 32 tests in `src/store/coord/tests.rs`, in both `OKF_TEST_STORE` modes. They include forced interleavings with a timeout on every wait: concurrent room creators at the limit, concurrent notices behind a held session row, concurrent touches on one connection, prune queued behind a touch, auto-archive queued behind a post, and a post queued behind the room lock while its author leaves.

## Changed

- The plan's Task dependencies graph: Task 3 depends on Task 2 as well as Task 1, because `sessions::touch` takes Task 2's `Caller`.
- The plan's Task 3 section gained a dated correction note listing the shipped signatures. Later tasks call these, so the note names each difference.
- `src/store/coord_migration_tests.rs` exports its `now` and `catalog` helpers to the store tests.

## Notes

- Every write takes `changesets::lock_catalog` first, so a deleted catalog refuses it. The three housekeeping functions (`prune`, `auto_archive`, `purge_archived`) only delete or archive existing rows across the store and take no catalog lock, and repeat their eligibility predicate on the outer statement so a row refreshed during a lock wait is spared (PostgreSQL re-checks only the outer `WHERE` after a wait; found in review of PR #1593); the cascade removes a deleted catalog's rows either way.
- `touch` also takes a per-user advisory lock. Without it, two calls on one connection naming different sessions could both claim `transport` and one would hit the partial unique index.
- `messages::insert` drops a mention of the author's own user or of the posting session, so "mentioning yourself never notifies you" holds in the store. A mention of the author's other session is kept.
- `pending_notice` locks the session row `FOR NO KEY UPDATE`, so two concurrent notices for one session cannot announce an event twice. It runs in its own transaction after `lock_catalog`; it is one statement after that.
- A taken live room name is `AlreadyExists` with the bare name as its path. The variant's generic message reads like a document error, so Task 6 should word its own refusal.
- Known limit (P6): ids come from an identity column, so a message that commits after a later-numbered one was announced can miss its notice. It still shows in `inbox`, `list_rooms` and `read_room`.
- `messages::insert` locks the room row in one statement and then checks membership in a second one with `FOR KEY SHARE` on the member row, so a `leave` that commits while the post waits is seen and a later `leave` waits for the post (found in review of PR #1593).
