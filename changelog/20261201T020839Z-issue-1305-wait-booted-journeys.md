# Issue 1305: journeys that sign in wait for the boot view

## Added
- `sign_in_password_returns_only_after_the_boots_first_view_has_rendered`
  (`tests/ui_e2e/login.rs`): the 1 s-delayed `/tree` journey, for
  `Ui::sign_in_password`. With its `wait_booted` call removed the journey fails.

## Changed
- Nine raw `ui.wait_visible("#app")` calls that follow a sign-in, a setup-link
  sign-in, an OIDC return or a reload now call `ui.wait_booted()`.
- Three calls that came straight after `Ui::login` or `Ui::sign_in_password`
  (which already wait for the boot view) are removed.
- One call is kept: the journey that holds the boot's `/tree` read and needs
  the view unsettled.

## Notes
- Pre-fix experiment for CLM-3564: with `Ui::login` stripped of `wait_booted`
  (3 runs), with the boot's `/tree` held (3 runs), and with the held read
  released after the route opened (3 runs), the browse suspended-view journey
  passed every time. The experiment did not reproduce the failure CLM-2810
  described.
