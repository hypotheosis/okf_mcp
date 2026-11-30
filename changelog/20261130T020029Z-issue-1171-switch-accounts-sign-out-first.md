# Issue #1171: switching accounts means signing out first

Since #1168, `GET /signin` with a live session answers 303 to the checked `return_to` and never draws the form. The issue asked how a person then switches accounts. The decision (option 1): leave it. Sign out, then sign in as the other account. No `/signin?switch=1`, no Account action, no change to sign-in behaviour.

## Changed
- `docs/reference/reader.md`: the section on the signed-in redirect says to sign out first to use another account, and that `return_to` only chooses the redirect target. The offline-copies table row and the closing note now say the account change follows a sign-out.
- `src/http/ui/js/pages/account.js`: the Account page subtitle ends with "To use a different account, sign out, then sign in as that account." The console has no Help page (its Help entries are sidebar links), so the Account page, which lists sessions and offers Sign out, is where it says so.
- `docs/operations.md` and `README.md` already describe the redirect correctly and are unchanged.
