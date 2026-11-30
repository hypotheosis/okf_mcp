# Issue 1276: the sign-in report test no longer races readyState

`ui_e2e::signin::the_sign_in_report_names_the_refusal_the_page_shows`
waited for `#signin-error` to contain "incorrect" and then asserted the
report's `ready_state` was "complete". The error can be drawn while
`document.readyState` is still "interactive", so the assertion failed on
some runs (it passed on nextest's retry).

## Changed

- tests/ui_e2e/signin.rs: before evaluating `SIGN_IN_REPORT`, the test
  waits (bounded by the harness's `WAIT`, through the existing
  `Ui::poll_eval`, no sleep of its own) for `document.readyState ===
  'complete'`. The assertion is kept: the field is diagnostic, and the test
  proves the report names the state it finds, not the timing of the load.

## Notes

- No new helper: `poll_eval` already does the bounded poll.
- It is the only ui_e2e test that asserts `ready_state` (grep over tests/).
- The race cannot be reproduced on demand, so no test fails without the
  wait deterministically.
