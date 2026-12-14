# Issue 1645: the sweep test retries transient container starts

## Added
- `pg_support::start_with_retry_keeping_labels`: the transient-start retry of `start_with_retry`, but every attempt keeps the labels the request already carries.

## Changed
- `start_with_retry` and the new function share one loop, `retry_transient_starts`. `start_labelled` and the new function share `start_cleaning_up`, which removes a failed attempt's container under the request's own start label.
- `db::tests::the_sweep_removes_only_the_dead_owners_container` starts its five containers through the new function, so Docker's "address already in use" refusal no longer fails the test.

## Notes
- The test asserts on each container's own start label and owner scope, so it cannot use `start_with_retry` (fresh label, real owner scope).
- A refused start leaves no container for the sweep to see: `start_cleaning_up` removes anything created under the label before the retry.
- The other bare `.start()` in `src/db.rs` (the zero-timeout leak test) wants the failure and stays. `tests/support/redis.rs` calls `start()` inside its own `start_labelled` path.
