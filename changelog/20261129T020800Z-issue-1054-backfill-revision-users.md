# Issue #1054: backfill revisions.user_id for non-main stores and console sessions

## Added
- `store::revision_users::backfill`: sets `revisions.user_id` on a store's
  revisions from their changesets' key ids (resolved through the account
  database with `changesets::opener_users`) and `session:<name>` ids (the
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

## Changed
- `Task::ALL` has an eighth task; `okf_housekeeping_runs_total` gets a
  `task="backfill_revision_users"` series.

## Notes
- Chosen over a CLI subcommand because every per-store job already has the
  replica-safe once-per-slot scheduling, the bounds and the per-store failure
  isolation; a subcommand would need all three again and someone to run it.
- A session name whose user was deleted and recreated under the same name
  resolves to the new user (a name is all the changeset records); the
  operations guide says so.
- Main-store revisions already filled by migration 0004 are skipped
  (`user_id` is set); its session revisions are filled here.
