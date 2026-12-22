# gate.sh: start lines name the head and the tree (issue #1331)

## Added
- Before a gate starts, `gate.sh` prints `gate.sh: start: <gate> head <full sha>, clean tree`, or
  `..., dirty tree (fingerprint <12 hex>), <n> changed file(s):` followed by one
  `gate.sh: start:   <XY> <path>` line per file of `git status --short` (the first 20, then
  `... and <n> more`). File names only, never diff contents.
- For `test`, `test-ui`, `narrow`, `agentic`, `mcpjam` and `worker` these are the first lines
  of the gate's output and of the saved `<head12>-<gate>-<random>.log`, so a log ties to a head
  without the record file. Other gates print them on stderr.

## Changed
- Built from the start state `gate-record.sh state` already takes (#1397), so the clean case adds
  no git call and a dirty tree adds one `git status`. A skipped gate and `AGENTIC_RECORD=0` print
  nothing. `tools/agentic/README.md` and the `gate.sh` header say so.

## Notes
- The result record and its `gate.sh: record:` line (#1397) already held the head and the dirty
  flag; what was missing was the same fact in the gate's own output and log.
- Tests: seven new cases in `tools/agentic/tests/run.sh` (`test_gate_start_*`).
