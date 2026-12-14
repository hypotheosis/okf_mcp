# M22 Task 10: the run-loop controller (issue #1326)

## Added
- `src/investigator/runloop.rs`: `run_loop`, generic over a `Turns` trait, with the lap order (unfinished journals first, then listed active catalogs after the cursor), idle backoff that doubles to the maximum and resets on work, a 3-failure set-aside, immediate set-aside of a catalog with an unusable journal, and a lap that ends on a busy provider or transport failure.
- `src/investigator/runloop_tests.rs`: tests on paused tokio time for every rule above.
- `supervisor::reason_code`, the public spelling of a `RunnerError` as a reason code.

## Changed
- `src/investigator/mod.rs` declares `runloop`.

## Notes
- Progress is judged by how the turn ended, never by run id or invocation count. A `completed` or `budget` turn counts as work only when that catalog's journal is no longer unfinished afterwards (one journal read, not a scan; the lap order is built with a set for membership, so every per-lap pass is linear in the catalogs).
- Suspended or unavailable catalogs are skipped for the lap even with an unfinished journal, so refused recoveries never set them aside.
- `config` or `contract` ends the loop whether returned as `Err` or as the summary's reason. Cancellation, including during catalog discovery, returns `Ok`.
- One log line per turn on target `okf_maintenance::loop`.
- Review round 1: any lap with work resets the idle delay, including a lap that ends on a busy provider or transport failure.
- Review round 2: the lap order uses a `HashSet` for membership instead of `Vec::contains` (it was quadratic); tests now script catalog-listing results (fatal and transient discovery failures) and cover a transport result from a turn in both forms (`Err(Transport)` and a `transport` summary).
