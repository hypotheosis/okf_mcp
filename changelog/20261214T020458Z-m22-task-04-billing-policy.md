# M22 Task 4: billing policy and the adapter's deadline (issue #1320)

## Changed

- `ModelRequest.budget_usd` is `Option<String>`: `Some` only for metered providers. `ClaudeAdapter::infer` refuses a request without it (`Config`).
- `Inference::deadline()` (default: the Claude child timeout) replaces the supervisor's fixed 90 s `CHILD`.
- The supervisor reserves and checks USD and tokens only for metered providers. Flat rate reserves 0 microdollars and keeps the invocation-count and time limits. `Supervisor::limits()` (Task 2's helper) is deleted.
- The journal no longer requires the reservation to strictly increase at an invocation start (the +1 invocation count is still required; the reservation still never decreases).
- `ModelUsage` derives `Default`.

## Tests

- Supervisor: `flatrate_ignores_usd_and_token_totals`, `flatrate_requests_carry_no_budget`, a metered request-budget test and an adapter-deadline test. Existing metered tests are unchanged.
- Journal: `investigator_journal_flatrate_start_keeps_reservation`.

## Notes

- Plan corrected in the same PR (Task 4 note).
