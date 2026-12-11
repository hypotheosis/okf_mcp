# Attachment sweep tests wait on locks by backend pid (#1535)

Two tests in `src/attachments/sweep_tests.rs` decided what a backend was waiting
for by matching `pg_stat_activity.query` text, which is stale and changes with any
rewording of the SQL.

## What changed

- `a_sweep_delete_on_a_locked_intent_row_...`: reads the blocker's backend pid and
  counts the backends `pg_blocking_pids` says wait on it, instead of matching
  `query LIKE 'DELETE FROM attachment_uploads%'`.
- `catalog_cleanup_waits_for_a_finalize_...`: waits for the cleanup with
  `test_locks::expect_row_lock_waiter` on the finalize's backend pid and
  `catalog_state`, instead of polling `query LIKE 'SELECT 1 FROM catalog_state ...'`
  with its own 20 s loop (the helper's limit is 10 s).

Test code only; no production change.
