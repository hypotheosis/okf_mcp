# remove-worktree.sh keeps the gate records of flaky tests (#1538)

`remove-worktree.sh` runs `cargo clean`, which deleted `target/gate-records/`, so
the first-try output of a flaky test was gone minutes after the merge.

## What changed

- Before the clean, `remove-worktree.sh` copies each record file that names a flaky
  test (a non-empty `flaky_tests` in a pass, or a `repeat` record with both passing
  and failing iterations), with the logs those records point at, to
  `<git-common-dir>/gate-records/<branch>/` and prints a `KEPT` line with the path.
- Records with only failed tests are not kept. This narrows the issue's "flaky or
  failed": a gate that failed and was fixed is routine, and a mutation check fails
  on purpose through gate records that look like any other failure.
- A log over 8 MiB is cut to its last 8 MiB, files older than 90 days are pruned,
  and the oldest files are deleted until the directory is within 64 MiB (never the
  files this run kept). `AGENTIC_KEEP_LOG_MIB`, `AGENTIC_KEEP_DAYS` and
  `AGENTIC_KEEP_MAX_MIB` set the three numbers.
- The directory is inside the repository's own `.git` and private to the user.
- A copy failure prints a warning and the removal goes on.
- README and brief-common.md say where the logs live now.
