# Issue 1645: the sweep test retries transient container starts

## Added
- Docker-free tests of the retry loop (see Notes).
- `pg_support::start_with_retry_keeping_labels`: the transient-start retry of `start_with_retry`, but every attempt keeps the labels the request already carries.

## Changed
- `start_with_retry` and the new function share one loop, `retry_transient_starts`. `start_labelled` and the new function share `start_cleaning_up`, which removes a failed attempt's container under the request's own start label.
- `db::tests::the_sweep_removes_only_the_dead_owners_container` starts its five containers through the new function, so Docker's "address already in use" refusal no longer fails the test.

## Notes
- The test asserts on each container's own start label and owner scope, so it cannot use `start_with_retry` (fresh label, real owner scope).
- A refused start leaves no container for the sweep to see: `start_cleaning_up` removes anything created under the label before the retry.
- The other bare `.start()` in `src/db.rs` (the zero-timeout leak test) wants the failure and stays. `tests/support/redis.rs` creates its containers through `super::pg::start_labelled` (redis.rs:99); its bare `.start()` calls (redis.rs:327-328) are in `start_again`, which restarts existing containers. Restarts are out of this fix's scope.
- Tests: `a_transient_refusal_is_retried_with_the_same_labels` and `a_permanent_failure_is_not_retried` drive `retry_transient_starts` with a stub starter, so the retry path is covered without Docker. They do not replace a real Docker refusal, which cannot be forced deterministically.
