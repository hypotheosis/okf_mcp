# Issue #1212: a late 401 no longer clears a newer sign-in's cookie

A request that carried a console session's cookie and was answered 401 after that session ended also answered with a `Set-Cookie` that cleared `okf_session`. With two tabs, tab A's request for the old session could be answered after tab B signed in as another account, and the clear removed the new cookie: tab B was signed out right after signing in. A cookie cannot be cleared "only if it still holds this value", and the clear did not depend on the value sent.

## Changed
- `src/http/console_session.rs`: `require_principal` answers a cookie that names no live session (and one whose user is gone) with the 401 and its challenge only. The private `unauthorized_clearing` is removed. Sign-out (`DELETE /api/v1/session`) and account deletion still clear the cookie.
- `src/http/api/testing.rs`: `Browser::apply_set_cookies`, the jar update `send` already did, split out so a test can deliver a late answer.
- `docs/operations.md`: the `GET /api/v1/session` row and the Sessions section say a dead cookie is not cleared, and why.
- `tests/ui_e2e/read.rs`: the helper's comment no longer says the 401 clears the cookie.
- `tools/agentic/lessons.md`: the #1183 rule no longer says the 401 clears the cookie.

## Added
- `a_late_401_for_the_old_session_leaves_the_new_sign_in_alone`: the held request is answered after a real `POST /signin` in the same browser; the late answer carries no clear, and the new session still reads as `alice`.
- `a_dead_cookie_keeps_answering_401_and_opens_nothing`: a revoked session's cookie is refused on a read and a write and stays in the jar.
- Four existing tests that asserted the clear (or the jar emptied by it) now assert its absence.

## Notes
- What relied on the clear: nothing found. The console and the reader read the 401 status (the reader wipes its copies and shows its signed-out screen on a 401; its account tag comes from `x-okf-account`, which a 401 never carries). `GET /signin` validates the session, so a dead cookie shows the form. A dead cookie authenticates nothing and carries no information: the server holds only the hash of a live session's id.
- A dead cookie now stays in the browser until the next sign-in overwrites it (same name and path) or its `Max-Age` ends.
- `docs/operations.md` used to say "a dead cookie is cleared" for `GET /api/v1/session`; that line changed with the code.
