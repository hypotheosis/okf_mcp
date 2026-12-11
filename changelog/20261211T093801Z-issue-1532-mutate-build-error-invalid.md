# gate-check.sh mutate: a build error is not a caught regression (#1532)

`gate-check.sh mutate` recorded `failed_as_expected` for any gate exit other than
0, 124, 2, 126, 127, 130 and 143. A mutation that does not compile makes cargo exit
101 before any test runs, so a build error counted as evidence that a test caught
the mutation.

## What changed

- For the gates that have parsed test counts (`test`, `test-ui`, `narrow`,
  `agentic`, `mcpjam`, `worker`), `failed_as_expected` now needs at least one failed
  test (plain or doctest, summed over every pass) in the gate record that
  `gate.sh` wrote for this run. A nonzero exit with `passes` `[]` or `null`, no
  record, or `failed` 0 is `invalid` (check exit 5).
- The record is picked by kind, gate name, head and arguments among the lines
  appended during the run, so another gate's record in the same file is never read.
- The mutation record has a new `tests_failed` field: the number counted, or `null`
  when there were no counts or the gate has none.
- `fmt`, `lint`, `dylint`, `release` and `build-release` have no parser, so their
  exit code stays the only evidence: any other nonzero exit is `failed_as_expected`.
- A timeout is still `hang`, and a pass is still `unexpected_pass`.

Tests: tools/agentic/tests/run.sh (build error, failed test, failed doctest,
nonzero exit with no failed test, timeout, a gate without counts, a foreign record
in the same file). Docs: tools/agentic/README.md and the header of gate-check.sh.
