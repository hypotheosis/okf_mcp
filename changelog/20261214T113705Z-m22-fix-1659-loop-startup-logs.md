# M22 fix #1659: run-loop startup check, legacy refusal message, lap line

Part of #1316. Meets three points of the provider-loop design that the M22
claims audit found unmet (CLM-5139, CLM-5154, CLM-5159).

## Changes

- `run-loop` now connects once after the config, secrets, lock, legacy-journal
  check and adapter, and lists the catalogs before the first lap. A refused
  credential or an unreachable server ends the command with that error's exit
  code (`permission` and `transport` are 4) and one `startup check failed` line
  with a fixed `reason`. Turns still open a fresh connection each, as built.
- An unfinished or unreadable `run-once` journal logs one line with
  `reason="legacy_journal"` that says to finish it with
  `okf-maintenance run-once`; the exit code stays 4.
- Each lap logs exactly one `lap` line (counts and fixed codes), replacing the
  `idle` line and the separate `catalogs set aside` warning (now the
  `set_aside` count). A lap cut short logs its counts so far with
  `ended="cancelled"` (signal) or `ended="fatal"` (fatal listing, turn or
  cursor-write error) and `sleep_seconds=0`. A turn still logs one `turn` line.
- The startup check runs under the same signal handling as the loop, so a
  signal during startup discovery exits 0 at once and starts no turn.

## Why

The design says startup verifies the credential once, the legacy refusal tells
the operator how to proceed, and each turn and lap logs one line. The merged
loop surfaced a bad credential as a failed turn, printed only
`runner journal failed`, and logged nothing for a lap with work.

## Tests

`run_loop_stops_at_startup_when_the_credential_is_refused`,
`run_loop_logs_a_startup_line_when_the_check_passes`, the legacy test extended
for the message, the signal test extended for the startup and lap lines, and
`each_lap_and_each_turn_logs_exactly_one_line_with_fixed_codes` and
`a_failed_listing_logs_one_lap_line_with_its_ending` in the loop tests.

Review round 1 added: `run_loop_stops_on_a_signal_during_the_startup_check_without_a_turn`
(child process, hung startup listing, bounded SIGTERM), and runloop tests for a
worked turn then a fatal turn, a fatal listing, and cancellation midway through
a lap.

Review round 2: a signal in a lap's last turn can come back as an `Ok`
summary with reason `cancelled`, so the lap would log `complete` or `global`
and a sleep that never happens. `run_loop` now checks the cancel token before
the lap's normal ending (every exit from the turn loop passes there) and logs
`ended="cancelled"` with `sleep_seconds=0`. Test:
`a_signal_in_the_last_turn_returned_as_a_summary_logs_the_lap_as_cancelled`.
