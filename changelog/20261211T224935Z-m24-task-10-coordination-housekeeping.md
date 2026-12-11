# M24 Task 10: coordination housekeeping, `prune_coordination` (issue #1588)

## Added
- `Task::PruneCoordination` (`prune_coordination`): a per-store housekeeping task, hourly. It deletes sessions not seen for 24 hours, archives live rooms idle longer than `[coordination] idle_archive_after`, and deletes rooms archived longer than `archived_retention` (members, messages and mentions cascade). Each step loops in batches of 500 rows, one bounded store transaction per batch, until a batch comes up short, and is reported through `Steps::note`.
- It runs whether or not `[coordination]` is enabled, so data from an earlier enabled period still expires.
- Catalog migration `0021_coordination_housekeeping_indexes.sql`: `coord_sessions_last_seen`, and the partial `coord_rooms_idle` and `coord_rooms_archived`. The three batch statements name no catalog, and migration 0020's indexes all lead with `catalog_id`, so each small batch would have scanned and sorted the store's whole table.
- Tests: `prune_coordination_expires_sessions_archives_idle_rooms_and_purges_old_archives`, `prune_coordination_runs_on_a_second_store`, `prune_coordination_still_expires_data_while_disabled`, `prune_coordination_loops_until_a_batch_comes_up_short`, and `housekeeping_batches_use_global_indexes_on_multi_catalog_data` (an `EXPLAIN` of the real statements on three catalogs' rows).

## Changed
- `sessions::PRUNE_SQL`, `rooms::AUTO_ARCHIVE_SQL` and `rooms::PURGE_ARCHIVED_SQL` are named `pub(crate)` constants (same text as before).
- `docs/operations.md`: the housekeeping list, the `task` label list, the `[coordination]` row (no request-path query while disabled; housekeeping still expires data) and a new "Coordination housekeeping" section.
- The closed-set series total in the metrics test is 184 (the task adds two outcomes).
- The plan's Task 10 carries a dated correction note.

## Notes
- The Task 9 heads-up asks for `.prrb/knowledge/modules/storage.md`; that file is not in this repository, so it is not changed here.
- Housekeeping takes no catalog lock; a batch that meets a row another transaction holds waits at most the bounded lock wait and fails the job, which is retried.
