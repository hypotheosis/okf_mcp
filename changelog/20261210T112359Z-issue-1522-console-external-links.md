# Console: optional links to companion apps (issue #1522)

## Added
- `[[external_links]]` config table (`name`, `url`), validated at start-up
  (`Config::validate_external_links`): at most 20 entries, a non-blank name of up
  to 64 characters with no control characters, and an absolute `https` URL with a
  host, no user info and at most 2048 bytes. The error names the entry's position
  and name. Config file only: no setting in the database, and no environment-variable form,
  like the other `[[...]]` tables such as `[[auth.oidc]]`.
- `external_links` on `GET /api/v1/whoami` (`[{name, url}]`, `[]` for none), so only
  a signed-in caller receives them. The public `/ui/brand.json` does not carry them.
- `drawExternalLinks` in `src/http/ui/js/core/shell.js`: a "Companion apps" group
  above the help links, built with `h()` (names as text, URLs as `href`), opening in
  a new tab with `rel="noopener noreferrer"` like the Billing
  link. With none configured no element is created.
- Tests: config parsing and refusals (`src/config.rs`), whoami serialization and
  anonymous refusal (`src/http/api/identity.rs`), and the ui_e2e journeys in
  `tests/ui_e2e/external_links.rs`.
- docs/operations.md: "Companion app links" and the `whoami` row.

## Changed
- The console CSP is unchanged: the data arrives over the same-origin `whoami` fetch
  and the links are plain navigations.

## Notes
- Names and URLs are operator-supplied, not secret, but they are served only behind
  a credential, so a deployment's internal app list is not public.
- The new tab matches the console's existing external links. Same-tab navigation
  would leave the single-page console.
