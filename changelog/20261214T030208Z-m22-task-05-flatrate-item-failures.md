# M22 Task 5: per-item provider failures under flat rate (issue #1321)

## Changed

- Flat rate: a model call that fails with `provider_http`, `truncated`, `provider_reply` or `invalid_proposal` fails only its item. The call is saved at once as `ProposalReady` with zero usage, no proposal and its code; accounting stays known and the run continues. The failed submission's summary is `Model call failed: <code>`.
- `provider_busy` is saved the same way and stops the run; the cleanup path now closes the run for it.
- A cancelled, child or otherwise interrupted call keeps the `unknown_accounting` stop. Metered behaviour is unchanged.
- Journal `validate`: a `ProposalReady` item may have no proposal only when its failure is a failed-call code (`failed_call`). The item reaches `SubmissionPending` only with its pending Submit, so a busy-path stop or a renewal before submission saves a valid journal.
- Recovery treats the per-item codes like `invalid_proposal`: not a run stop.

## Tests

- Supervisor: `flatrate_item_failure_reports_that_item_and_continues` (four codes), `flatrate_busy_provider_stops_the_run_cleanly`, `metered_item_failure_is_still_unknown_accounting`, `flatrate_cancelled_call_keeps_the_unknown_accounting_stop`, `flatrate_item_failure_survives_a_renewal_before_its_submission`, `flatrate_item_failure_recovers_after_a_crash_before_submission`.
- Journal: `a_failed_flatrate_call_saves_as_proposal_ready_without_a_proposal`.

## Notes

- Plan corrected in the same PR (Task 5 note); later tasks use none of the changed helpers.
