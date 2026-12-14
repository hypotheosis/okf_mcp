# M22 Task 1: provider runner error codes

Issue #1317, part of #1316.

## What changed

- `src/investigator/error.rs`: `RunnerError` gains `ProviderHttp`, `ProviderBusy`,
  `Truncated` and `ProviderReply`. All exit with code 4 and have fixed display text
  that never carries provider text. Test: `provider_failures_are_runtime_failures`.
- `src/investigator/supervisor.rs`: `kind` maps them to `provider_http`,
  `provider_busy`, `truncated`, `provider_reply`; `failure_kind` parses them back.
- `src/investigator/journal.rs`: `valid_failure` accepts the four codes, so a journal
  that records one still loads.

## Plan

The plan's Task 1 matched the code; no plan edits were needed. Later tasks (per-item
failures, the cleanup list) already cover how the supervisor treats these codes.

## Review round 1

Brooke asked for regression tests of the persisted reason-code contract:
`provider_failure_codes_round_trip_through_kind_and_failure_kind` (supervisor tests)
and `investigator_journal_keeps_provider_failure_codes_exactly` (journal tests,
codes kept exactly in `stop_reason` and `work[0].failure`). This file was renamed
to the compact UTC clock form.
