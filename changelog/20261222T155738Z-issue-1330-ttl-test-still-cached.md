# Issue 1330: `a_change_no_message_described_is_read_after_the_ttls` raced its own TTL

## Cause

The test set `catalog_ttl` and `credential_ttl` to 200 ms, cached a key, a
catalog row and a label, made three silent database changes, and only then
asserted "still cached". When the changes took longer than 200 ms (a loaded
machine) the entries had already expired and the assertions failed, though
nothing was wrong. Same shape as issue 1311. It had not been seen failing.

## Changed

- `src/app.rs`: the test keeps its 200 ms TTL, because it exists to show that
  moka's own TTL timer re-reads silent changes, and now asserts only the
  re-read after `TTL + 200 ms`. A slow machine can only make that wait longer
  than needed. The "still cached" checks moved to a new test,
  `a_change_no_message_described_is_not_read_before_the_ttls`, on a one-hour
  TTL that cannot pass mid-test. Setup is shared in `app_with_silent_changes`.
  No production code changed.

## Notes

- `mark_all_stale` was not used to force expiry here: it would stand in for
  the TTL timer, the very thing this test proves.
- The new control test also keeps the TTL test from passing vacuously: if every
  read went to the database, the control would fail.
- Other short-timer tests seen and left alone: `an_idle_entry_expires_but_a_used_one_stays`
  in `src/cache/bounded.rs` (800 ms idle time, issue 921).
