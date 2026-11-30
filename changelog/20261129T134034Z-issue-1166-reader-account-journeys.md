# Issue 1166: Reader Account journeys for the signed-out answer and an offline open

## Added
- `tests/ui_e2e/read.rs`: `account_opened_after_the_session_ended_shows_sign_in` (the session is
  revoked on the server, Account opens, the reader shows sign-in and no copies are left) and
  `an_offline_account_open_keeps_the_session_for_the_by_me_filter` (Account opens offline in the
  reduced view, then home's "By me" filter still lists the owner's changes from the stored session).

## Changed
- Nothing outside the tests.

## Notes
- Each journey was shown to be real by breaking `checkSession` in `main.js` temporarily (ignoring
  the 401; clearing `state.session` on an offline read): each went red, then the change was reverted.
- The shared minimal-`ctx` helper from the issue was not added: the Account and home screens need
  different `ctx` members, so one helper would not remove the duplication.
