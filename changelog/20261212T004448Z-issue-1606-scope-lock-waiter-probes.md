# Issue #1606: scope the lock-waiter probes to the test's own databases

## Changed
- `src/mcp/coord_piggyback_tests.rs`: the two lock-waiter counts (`a_late_catalog_is_bounded_by_the_time_left_in_the_budget` and the slow-lookup test) share a `LOCK_WAITERS_HERE` query scoped with `crate::test_locks::own_databases!("datname")`.
- `src/store/oauth/grants.rs`: `wait_for_lock_waiters` is scoped the same way; unscoped, another test's waiter could end its wait early.
- `tools/agentic/lessons.md`: a rule for counting lock waiters on the shared test server.

## Notes
- Root cause: the suite shares one Postgres server (one database per test), and `pg_stat_activity` lists every database's backends. The unscoped count saw other tests' lock waiters, so the test failed under concurrent load (both tries) and passed alone.
- Confirmed with a temporary experiment on a shared server (`scripts/test-pg.sh run`): with a backend blocked on a lock in another test database, the unscoped probe counted 1 and the scoped probe 0. It was not a coordination statement outliving its budget: each catalog's first `coord_sessions` statement is bounded by `bound_until` and aborts its transaction on timeout, and the test runs no housekeeping (`NO_WORKER`).
- Tests only; no production code changes.
