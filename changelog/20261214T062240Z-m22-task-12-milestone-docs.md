# M22 Task 12: documentation, example config and the milestone changelog (issue #1328)

Epic #1316 (M22: provider kinds and the `run-loop` command). Task 12 of
`docs/superpowers/plans/2026-11-30-okf-maintenance-provider-loop.md`. Design:
`docs/superpowers/specs/2026-11-30-okf-maintenance-provider-loop-design.md`.

## The milestone

The maintenance runner gained a second provider kind, a flat-rate
OpenAI-compatible endpoint, and a command that works through every catalog it
reaches without a scheduler: `okf-maintenance run-loop --config <file>`.

- Provider kinds in a `[provider]` table (`claude_cli`, `openai_compatible_flatrate`),
  with the legacy flat Claude keys still loading as `claude_cli`, and one secret
  variable per kind (`ANTHROPIC_API_KEY`, `OKF_MAINTENANCE_PROVIDER_KEY`).
- A billing policy: metered checks unchanged for `claude_cli`; none for flat rate beyond
  `max_invocations` and the deadline; `ModelRequest.budget_usd` is optional.
- The flat-rate adapter: strict `json_schema`, no redirects, a 1 MiB reply cap, three
  attempts with `Retry-After` honoured and capped, one call at a time, nothing sensitive
  logged. New reason codes `provider_http`, `provider_busy`, `truncated`, `provider_reply`.
- Per-item provider failures that fail one item and let the turn continue.
- `list_catalogs` as the tenth allowed tool, and a directory connection.
- The loop's state on disk (`lock`, `cursor`, `catalogs/<sha256>/`) and the loop
  controller: lap order, cursor, idle backoff, failure scopes, set-aside.
- The `run-loop` command, signal handling and the fixed `okf_maintenance::loop` log target.

### Per-task changelogs

| Task | Issue | Changelog |
|---|---|---|
| 1 | #1317 | [provider error codes](20261214T010128Z-m22-task-01-provider-error-codes.md) |
| 2 | #1318 | [provider kinds](20261214T004912Z-m22-task-02-provider-kinds.md) |
| 3 | #1319 | [loop config](20261214T020728Z-m22-task-03-loop-config.md) |
| 4 | #1320 | [billing policy](20261214T020458Z-m22-task-04-billing-policy.md) |
| 5 | #1321 | [flat-rate item failures](20261214T030208Z-m22-task-05-flatrate-item-failures.md) |
| 6 | #1322 | [OpenAI-compatible adapter](20261214T030132Z-m22-task-06-openai-adapter.md) |
| 7 | #1323 | [provider adapter selection](20261214T051441Z-m22-task-07-provider-adapter-selection.md) |
| 8 | #1324 | [`list_catalogs` and the directory connection](20261214T021229Z-m22-task-08-list-catalogs-directory.md) |
| 9 | #1325 | [loop state](20261214T005351Z-m22-task-09-loop-state.md) |
| 10 | #1326 | [run-loop controller](20261214T041549Z-m22-task-10-run-loop-controller.md) |
| 11 | #1327 | [run-loop command](20261214T055346Z-m22-task-11-run-loop-command.md) |

## This task

### Added

- `examples/maintenance/config-flatrate.toml`: a disabled example (`allow_model_upload =
  false`, placeholder `.invalid` hosts) for `run-loop`.
- `flatrate_example_config_loads_as_a_loop_config` in `tests/investigator_cli.rs`: the
  example loads as a `LoopConfig`, names the flat-rate provider and its key variable,
  and gives no consent.
- `docs/operations.md`: "Provider kinds and secrets", "The run-loop command" (laps, idle
  backoff, failure scopes, logs, shutdown, state layout, the legacy-journal refusal, key
  rotation, the Deployment), and "Privacy and a live check before deploying run-loop".
- `docs/maintenance-kubernetes.md`: a Deployment section (one replica, `Recreate`,
  arguments, secrets, token, state, restarts, grace period, no probes).

### Changed

- `README.md` lists `run-loop` among the runner commands.
- `docs/operations.md` no longer calls the runner one-shot only, and says the fixed log
  filter also passes the loop's target.
- The plan's Task 12 has a dated correction note.

## Notes

- Follow-up #1653: a test that a stalled OpenAI-compatible request reaches its timeout.
- The claims audit of the docs and the design found spec and code differences. Two were
  resolved by amending the spec (pgrace, 2026-12-14): one MCP connection per turn, and
  `run-once` keeping `lock` and `journal.json` directly in `state_dir`. Five were fixed in
  code by follow-up issues, all merged before this PR:
  - #1657 (PR #1661): under flat rate a child failure, lost task, overdue call or
    crash-interrupted invocation fails one item (`child`) and the run continues.
  - #1658 (PR #1660): a finished journal re-binds to a rotated maintenance token; an
    unfinished one, or any other binding change, still refuses. The rotation docs follow it.
  - #1659 (PR #1662): a startup `list_catalogs` check, a legacy-journal refusal that names
    `run-once`, and one `lap` log line per lap (replacing the `idle` and set-aside lines).
  The operations and Kubernetes docs describe the merged behaviour.
- The M22 claims audit covering the design's promises and these docs is recorded in
  `claims.json`.
- Nothing here calls a provider. Heavy gates run once after the review.
