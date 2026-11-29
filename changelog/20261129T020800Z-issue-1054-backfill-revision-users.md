# Issue #1054: backfill revisions.user_id for non-main stores and console sessions

## Added
- `store::revision_users::backfill`: sets `revisions.user_id` on a store's
  revisions from their changesets' key ids (resolved through the account
  database) and `session:<name>` ids (the
  user of that name, where one exists). Only `user_id IS NULL` rows are
  touched, so it is idempotent. Key ids are resolved 200 at a time and
  revisions set 1000 per statement, each in a short bounded store
  transaction; the account database is never read inside one.
- The per-store housekeeping task `backfill_revision_users`, daily, so the
  cluster runs it once per store and slot and a store that is down fails
  only its own job.
- Tests: non-main store revisions, session resolution and an unknown name,
  a rerun, bounded batches, and an unreachable store.
- docs/operations.md: "Backfilling revision users".

- Catalog migration `0006_revisions_unset_user_index.sql`: the partial index
  `revisions_changeset_unset` (changeset id, where `user_id IS NULL`),
  built `CONCURRENTLY` like 0005, registered in `CATALOG_CONCURRENT_INDEXES`
  so a failed build is dropped and rebuilt. Without it, the job's `user_id
  IS NULL` check was a heap filter and a fully filled changeset cost a read
  of every one of its revisions each day. A test shows with `EXPLAIN` that
  both of the job's statements read it.

## Changed
- `Task::ALL` has an eighth task; `okf_housekeeping_runs_total` gets a
  `task="backfill_revision_users"` series.

## Notes
- Chosen over a CLI subcommand because every per-store job already has the
  replica-safe once-per-slot scheduling, the bounds and the per-store failure
  isolation; a subcommand would need all three again and someone to run it.
- A session revision is credited only when it was made at or after the
  `created_at` of the user now holding the name, so a deleted user's console
  edits are never given to a later user of the same name (they stay null).
- Main-store revisions already filled by migration 0004 are skipped
  (`user_id` is set); its session revisions are filled here.
- Steady state (round 1 of the review): revisions that stay null for good
  (a key no user owns, an unknown session name, a session edit made before
  the user now holding the name existed, a later publish by a userless key)
  keep their index entries, and their key ids are looked up again against
  the account database daily, 200 per read, with no write. Remembering the
  unresolvable ids would need a marker per changeset, so it is not built. A
  deleted key's changesets drop out once the store cleanup clears their
  key id.
- The `created_at` guard is enough only because a user's name never changes;
  a comment in `revision_users.rs` says to revisit it if renames are added.
