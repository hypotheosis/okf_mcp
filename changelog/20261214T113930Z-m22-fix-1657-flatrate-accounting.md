# M22 fix 1657: flat rate does not require known accounting

Issue #1657, part of #1316. Found by the milestone claims audit (CLM-5128): the
design's billing policy says `accounting_known` is not required under flat
rate, but any unknown call outcome still ended the run with `unknown_accounting`.

## Change

- `src/investigator/supervisor.rs`: under `openai_compatible_flatrate`, a call
  whose task failed without a result, or which outran `Inference::deadline()`,
  is recorded through `record_flatrate_failure` as the per-item failure `child`
  (zero usage). The run continues. For an overdue call the supervisor cancels
  and awaits that call; the `child` run stop in `check` and the heartbeat now
  applies to metered runs only.
- `src/investigator/journal.rs` (one line): `child` is accepted by
  `failed_call`, so a saved `ProposalReady` item without a proposal validates.
- Plan note in `docs/superpowers/plans/2026-11-30-okf-maintenance-provider-loop.md`.

## Decisions

Per-item: `child` (task failure, per-call deadline),
also recovery of a crash-interrupted invocation (turned into a `child` item
failure when `run_once` loads the journal). Run-ending, unchanged: process
cancellation (`cancelled`) and `provider_busy`. Metered behaviour is unchanged.

## Tests

Flat rate with a failed child call continues; flat rate with an overdue call
fails each item and completes; metered child failure still stops with
`unknown_accounting`; signal cancellation still stops the run.
