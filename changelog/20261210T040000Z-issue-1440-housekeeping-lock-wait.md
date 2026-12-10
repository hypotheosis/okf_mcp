# Issue 1440: the housekeeping lock-wait test no longer reads query text

Date: see the file name (UTC).

`the_ticker_stops_at_shutdown_while_a_tick_is_blocked` (src/housekeeping.rs)
decided the tick was blocked by matching `pg_stat_activity.query` against
`'%apalis.jobs%'`, which can show stale text. It now calls
`crate::test_locks::wait_waiter(conn, holder)`, which reads `pg_locks` and
`pg_blocking_pids` and so needs no query-text condition. The wait is still
tied to the holder's backend pid, so another test's lock cannot satisfy it.
The 10 s wait limit of the helper replaces the 30 s `PATIENCE` here.

Other tests still matching `pg_stat_activity.query` for a lock wait:
`src/attachments/sweep_tests.rs:177` and `:697`. They are candidate
follow-ups, not changed here. The LISTEN matches are connection-presence
checks, not lock waits.
