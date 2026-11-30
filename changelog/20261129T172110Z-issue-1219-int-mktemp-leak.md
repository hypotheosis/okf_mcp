# Issue 1219: a group-wide Ctrl-C can no longer leak an unregistered temp file

## Cause

`agentic_cap_mktemp` (`tools/agentic/lib.sh`) registers a temp file in the
statement that creates it, `files+=("$(mktemp ...)")`, so a signal sent to the
shell finds the file registered. But the `$(...)` subshell does not keep the
caller's recording traps. A Ctrl-C at the terminal sends INT to the whole
foreground process group, the subshell included, and the subshell then dies with
the default action. If that happens after `mktemp` created the file and before
the name was printed, nothing ever registered the file and
`agentic_cap_finish` could not remove it. The same holds for a group-wide TERM.

## Fix

The subshell ignores INT and TERM before it runs `mktemp`:
`$(trap '' INT TERM; mktemp "$2")`. An ignored signal stays ignored in the
`mktemp` it runs.

- Before the `trap`, the subshell has created nothing, so a signal that kills it
  leaves no file.
- After it, the subshell cannot be killed by INT or TERM, so it always prints
  the name, and the caller registers the file. The caller still receives the
  signal and records it as before.
- The immunity lasts for one `mktemp` call, so it is bounded.

The other option in the issue, a per-call directory with a known name removed
whole at the exit, was not taken: the directory has to be created by a
statement a signal can interrupt too, so it needs its own register-then-create
ordering and a recursive removal, and the temp files' templates belong to the
callers (`remove-worktree.sh`, `watchdog.sh`, `lib.sh`). Ignoring the signals
closes the window itself with one changed statement. KILL cannot be ignored and
nothing can clean up after it.

All three callers (`agentic_run_captured`, `bounded_capture` and
`clean_build_output_steps`) go through `agentic_cap_mktemp` and are unchanged.

## Tests

- `test_a_group_wide_signal_does_not_leak_the_file_mktemp_just_made`: a stub
  `mktemp` creates the file and then sends INT (or TERM) to its whole process
  group, in a session of its own. Without the fix the file is left behind and
  the test fails; with it the caller gets 130 (143) and no file remains.
- `tests/signal-sweep.sh` and its `run.sh` driver now cover what the invariant
  claims:
  - every scenario runs with INT as well as TERM (four tests: two groups of
    scenarios, one per signal, so `run.sh`'s jobs share the time, #1216);
  - `printf` is wrapped (a `printf -v` only assigns, so it is not counted), and
    a statement that runs after the signal and has a bare redirect (not to
    `/dev/null` or `&N`) is reported. The redirect is read from bash's
    `BASH_COMMAND`, which includes the statement's redirects. (A first version
    read the statement's source line through `BASH_SOURCE`; review found that
    it records nothing for the two functions the driver sources through a
    process substitution, whose `/dev/fd` path is closed by the time the DEBUG
    trap runs, and it also misreads the `|| status=$?` part of a multi-line
    statement. Reading `BASH_COMMAND` has neither problem.) Mutation checks: an
    unguarded `: >/dev/stderr` followed by `: >>/dev/stderr` in
    `bounded_capture_steps` and in `clean_build_output_steps` turns the INT
    sweep red in each, with "redirect" records for them;
  - new scenarios: `mktemp` failing (`agentic_run_captured`, `bounded_capture`,
    `clean_build_output`), and `bounded_capture`'s `-q` and `-i`.
- Not done: injecting twice on one line, which the issue lists as optional.
