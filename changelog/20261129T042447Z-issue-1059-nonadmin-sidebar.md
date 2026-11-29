# Issue 1059: a journey for the non-admin account sidebar

## Added
- `tests/ui_e2e/nav.rs`: `a_non_admin_account_session_sees_catalogs_and_your_account_but_no_administer` signs in as a member (password sign-in, read on `main`) and asserts the whole sidebar: the search box, Catalogs (Browse, Recent changes, Import & export), Records (Findings, Runs, Changesets, Audit, Unlocks), Your account (My keys, My grants, Account, Catalogs), and no Administer group.

## Changed
- Nothing outside the tests.

## Notes
- The page waits for the whole expected sidebar to appear (a polled comparison), not a fixed sleep, because the login boot race (#1237) can draw the groups twice.
- Audit and Unlocks show for an account session (`shows('audit')` is true for any session), which the issue text does not list. The journey records what `shell.js` does.
- Checked by two temporary edits to `shell.js`, each made the journey fail and each reverted: hiding Your account/Catalogs for an account session, and showing Administer to everyone.
