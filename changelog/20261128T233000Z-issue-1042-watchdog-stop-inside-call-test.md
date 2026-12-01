# Issue #1042: a stop inside a watchdog call leaves no temp file

The flake in `test_watchdog_abandons_a_ps_reread_it_cannot_stop` came from
stopping the watchdog while a `bounded_capture` call held its temp file. The
single exit added by #1193 (PR #1218) already closes that window:
`agentic_cap_finish` (lib.sh) removes every registered temp file on every path.

This change adds regression coverage and a diagnostic only:

- `test_watchdog_leaves_no_temp_file_when_termed_inside_an_abandoned_call`
  sends TERM once a stub `ps` (ignoring TERM, with a detached grandchild) has
  written its start marker, so the stop lands inside the capture every time.
- `want_empty_tmp` names each leftover temp file and its age, and is used by
  `watch_abandoning` and the new test.
