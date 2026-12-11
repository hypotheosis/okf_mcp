# Issue 1521 (part 1): remember consent per user and client; prompt=none and prompt=consent

A person who approves an MCP client on the consent page no longer sees the page on every
reconnect. This is part 1 of 2; part 2 adds the console list and removal of remembered clients.

## Added

- Accounts migration 0059: `oauth_consents` (one row per user and client: the client
  fingerprint, default catalog, catalog count, last use) and `oauth_consent_catalogs`.
- A remembered consent is written in the grant's transaction on approval, for CIMD clients
  always and for DCR clients only with the new `oauth.remember_consent_dcr` (default false).
- A silent path in `GET /oauth/authorize`: a new self-issued grant of exactly the remembered
  catalogs and levels, then the code. It needs an unchanged client fingerprint, an exactly
  matching registered redirect URI (never the loopback any-port rule), a ceiling that still
  covers the levels, no deleted catalog, use within `oauth.idle_grant_revoke_after`, and a
  per-user cap of at most 10 silent issues in any 10-minute window (a strict sliding
  window in memory, per replica). A failure to mint or store the code redirects to the
  client with `server_error` and revokes the unused grant.
- `prompt`: `none` answers `login_required`, `consent_required`, `server_error` or a code and
  never shows a page; `none` with another value is `invalid_request`; `consent`, `login` and
  `select_account` always show the page. `prompt` survives `/signin`.
- Audit actions `oauth.consent_reused` and `oauth.consent_forgotten`; `oauth.grant_created`
  gets `"consent": "remembered"` on a silent issue.
- A one-line note on the consent page saying the choice is remembered.

## Changed

- Revoking a grant, or editing its catalogs, deletes the consent it made.
- Housekeeping deletes remembered consents idle longer than `oauth.idle_grant_revoke_after`.
- `create_self_issued` is now `create_self_issued_with`, taking a consent mode; the code
  minting tail of `finish` is shared as `mint_code`, which `mint_and_send` wraps for the interactive page answers.

## Notes

- Idle grant revocation deliberately does not forget the consent.
- There is no `scope` parameter; widening (an identity or redirect change, a ceiling that no
  longer covers the levels, a deleted catalog) shows the page or answers `consent_required`.
- Documented in `docs/operations.md` (Remembered consent).
