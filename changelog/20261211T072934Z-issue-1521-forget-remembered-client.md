# Issue #1521, part 2: forget a remembered client in the console

## Added

- `GET /api/v1/me/consents` lists the signed-in user's remembered clients (opaque `id`,
  client name and host, catalogs and levels, default catalog, `created_at`, `last_used_at`),
  most recently used first, at most 200.
- `DELETE /api/v1/me/consents/{id}` forgets one: it revokes every live grant the user holds for
  that client, deletes the consent, and answers `{grants}`. An unknown id, another user's
  consent, or one already forgotten answers 404. Session only; a bearer caller gets 403 and a
  session write needs `X-OKF-CSRF`, as for the other `/me` writes.
- A "Remembered clients" section on My grants with a Forget button and a confirm dialog.
- `consents::forget` and `consents::list` in the store. The audit entry is
  `oauth.consent_forgotten` with reason `console` and `grants` (how many were revoked); each
  grant also records `oauth.grant_revoked`.

## Changed

- `keys::record_revocation` is `pub(crate)`, so the forget runs the same revocation tail
  (audit entry and cache invalidation) as any other revocation.
- docs/operations.md: the API reference counts (Your account 19 to 21, total 110 to 112), the
  two routes, the audit action's details and the Remembered consent section.

## Notes

- No migration: the opaque consent id came with 0059.
- The forget takes the user's row `FOR NO KEY UPDATE` (so a grant issue in flight finishes first,
  and a later one waits and finds no consent), then each grant's rows, then the consent row, and
  records the revocations last, the lock order every other revocation uses.
- The "Your account" table already listed more rows than its stated count before this change;
  the stated counts were moved by the two new routes only.
