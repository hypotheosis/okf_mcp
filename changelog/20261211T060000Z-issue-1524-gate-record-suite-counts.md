# Gate records: counts for the agentic, mcpjam and worker gates (#1524)

`tools/agentic/gate.sh` now saves the output of the `agentic`, `mcpjam` and `worker` gates beside
their record, and `gate-record.sh` parses each suite's own summary line into `passes` (one pass
whose mode is `agentic`, `vitest` or `node test`), so a PR can cite the record instead of retyping
"257 passed, 0 failed".

- `agentic`: `N passed, M failed (jobs: J)` from `tools/agentic/tests/run.sh`, failed names from its `FAIL` lines.
- `mcpjam`: vitest's `Tests` line (not `Test Files`), failed names from its `FAIL` lines.
- `worker`: node:test's `tests`, `pass`, `fail`, `cancelled`, `skipped` and `todo` lines (Node 24 and the Node 18 TAP form).
- A log with no summary line (the suite did not run, or died first) has `passes: []`; the exit code is then the only count.
- The parser is chosen by gate name, so the `test` gate (whose log also holds the worker run's node output) is unchanged. `test-ui` already parsed `cargo test` output; it only gained a test.
- Tests in `tools/agentic/tests/run.sh`; `tools/agentic/README.md` describes the new record fields.
