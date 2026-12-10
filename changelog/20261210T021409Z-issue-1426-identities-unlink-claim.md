# Issue 1426: CLM-1787 retired, its replacement recorded

Date: see the file name (UTC).

CLM-1787 said a second overlapping unlink on the Account page "cannot be
driven" (a sentence from the #778 PR body). It can: the ui_e2e journey
`a_late_older_identity_list_does_not_redraw_over_a_newer_one`
(`tests/ui_e2e/account.rs`, added in 04d8032f) links two identities on a
password account, holds `GET /me/identities` across the first unlink,
unlinks the second, releases the older answer and checks the list. And
`drawIdentities()` already discards a superseded read (`identityReads`,
`src/http/ui/js/pages/account.js`, commit 8b2b5e59), the same numbering
#778 gave the sessions read. So no product or test change.

- `claims.json`: CLM-1787 refuted and retired; CLM-4533 (derived from
  CLM-1780) records the journey and the guard, supported.
- Mutation check (`gate-check.sh mutate`, record
  `target/gate-records/57d6b5afc7df.jsonl`): with the
  `if (!current()) return;` guard removed, the journey fails with "the
  older read redrew the linked accounts" (`failed_as_expected`).
