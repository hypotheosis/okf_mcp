# Issue 1267: `expect.sh start` could leak an unregistered `.new.*` temp file

## Cause

`expect.sh start` made its temp file with a bare `mktemp` and then `mv`d it
into place. An INT or TERM between the two (or a `printf` that failed) left a
`.new.*` file in `<git-common-dir>/agentic-expect/`, where nothing removed it.
It is the class of leak #1219 closed inside `agentic_cap_mktemp`, in a path
that did not use that helper.

## Changed

- `tools/agentic/expect.sh`: `start` now writes the entry in
  `write_expectation`, between `agentic_cap_begin` and `agentic_cap_finish`
  (lib.sh, "Signals"). The temp file is created with `agentic_cap_mktemp`, so
  it is registered by the statement that creates it and immune to a group-wide
  INT or TERM. The exit removes it if the `mv` never ran; after a successful
  `mv` the registered name no longer exists, so the removal does nothing and
  the entry stays. A recorded signal is re-raised at the exit, so `start`
  still ends by the signal (130 or 143).
- `tools/agentic/tests/run.sh`: three tests for `start`: the entry is written
  and no `.new.*` file remains; a group-wide INT or TERM right after `mktemp`
  creates the file leaves no file and no entry (modelled on the #1219 test); a
  failed write (read-only temp file) fails the command and leaves no file.

## Notes

- Checked by mutation: with the old bare `mktemp` back in `expect.sh`, the
  signal test and the failed-write test fail with a leaked `.new.*` file; with
  the fix they pass.
- The optional sweep of old `.new.*` files was not added.
