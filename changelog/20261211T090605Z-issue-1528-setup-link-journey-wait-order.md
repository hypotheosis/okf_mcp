# Issue #1528: the setup-link journey no longer races its own redirect

## Changed

- `a_setup_link_sets_a_password_and_the_console_shows_the_user` (`tests/ui_e2e/signin.rs`) now
  waits for `#whoami` to read "Alice - read" before it calls `wait_booted`. The setup form is a
  plain POST answered with a 303 to the console, so right after the click the page is still
  navigating. `wait_booted` ran a script in the page, and a failed evaluation there panicked at
  once.
- `Ui::poll_eval` and `Ui::poll_eval_reporting` (`tests/ui_e2e/harness.rs`) now treat a failed
  evaluation as "not yet" and poll again. On a timeout the panic message carries the last
  evaluation error. `Ui::wait_booted` times out through `poll_eval_reporting` with
  `SIGN_IN_REPORT`, so a recurrence prints the page's path, navigation status, ready state,
  `#app` and `#whoami` state and the session status, never a cookie, token, setup link or typed
  value.

## Evidence

The cause is the most likely race found by reading the code. No failing output was kept, so it
is not confirmed by observation. The diagnostics are there to settle it if the test fails again.
