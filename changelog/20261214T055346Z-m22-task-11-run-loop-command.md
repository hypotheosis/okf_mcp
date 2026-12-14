# M22 Task 11: the `run-loop` command (2026-12-14)

Issue #1327, Task 11 of `docs/superpowers/plans/2026-11-30-okf-maintenance-provider-loop.md`
(epic #1316). Wires the loop controller (Task 10) to the real adapter, directory
connection and per-catalog journals.

## Added

- `okf-maintenance run-loop --config <file>`: loads `LoopConfig` (which refuses a
  metered provider), the secrets of the configured provider kind from the environment
  only, and `LoopState` (which refuses an unfinished `run-once` journal). It builds one
  `ProviderAdapter` for the process and runs `runloop::run_loop` until SIGINT or SIGTERM.
  Each turn opens its own connection and runs `run_once_with_deadline` on that
  catalog's journal; a signal cancels after the in-flight call.
- `Backend::connect_directory` and a small `DirectoryClient` trait in the bin, so tests
  replace the directory connection.
- Tests (`src/bin/okf-maintenance/tests.rs`): `run_loop_refuses_a_metered_provider`,
  `run_loop_refuses_an_unfinished_legacy_journal`, and a subprocess test that sends
  SIGTERM after the second turn's connection and checks the clean exit, one adapter,
  a fresh connection per turn and that only the loop's log target reaches stderr.

## Changed

- The CLI's fixed log filter passes the loop's target (`okf_maintenance::loop`, info) as
  well as the rejection line. Its fields are catalog ids, counts and fixed reason codes.
- The plan's Task 11 has a dated correction note.

## Notes

- No key or token is logged, printed or put in an error; the tests use canary values and
  check stderr and stdout for them.
- Heavy gates run once after the review.
