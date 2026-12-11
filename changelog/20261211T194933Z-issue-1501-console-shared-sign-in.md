# Issue 1501: the console's front door is the shared sign-in

## Added

- `account_sign_in` in `GET /ui/brand.json`: whether `/signin` has an
  account method to offer (`public_url` set and a password, a passkey or an
  OIDC provider on). `signin::offers_account_sign_in` computes it from the
  same view `/signin` draws.
- `/ui/?signin=key`, the explicit API-key entry: the console shows its key
  card there and never leaves for `/signin`.
- Browser journeys in `tests/ui_e2e/console_sign_in.rs`: both landing URLs,
  deep-link return, session resume, ended session, a refusal while the
  session is still valid, the key alternative, a server without
  `public_url`, and a server that cannot answer.

## Changed

- A visitor to `/` or `/ui/` with no session and no stored key goes to
  `/signin?return_to=/ui/<hash>` when `account_sign_in` is true, instead of
  seeing the API-key card. An ended session and an explicit sign-out do the
  same. The card stays for a refused key, an account-deletion notice, a
  server that cannot be reached or that answers with an error, and a
  session that `/api/v1/session` still accepts (so the console and `/signin`
  never redirect each other).
- `/signin`'s "Use an API key instead" links to `/ui/?signin=key` (was
  `/ui/`).
- The browser journeys that opened the card on a server with `public_url`
  now expect `/signin`; `Ui::fill_login` opens the key entry.
- `docs/operations.md` describes the front door, the key entry and the new
  brand field.

## Notes

- Decision: the console reads `account_sign_in` from the existing public
  `/ui/brand.json` rather than a new endpoint or a server-side redirect, so
  the static `/ui/` route stays stateless. Alternative: a stateful redirect
  in `ui::routes`.
- Decision: a stored API key still wins over the redirect (the visitor chose
  it), and a refused key shows the card with its message.
- Decision: signing out after deleting an account keeps the card, because
  `/signin` cannot show the "Your account was deleted" notice.
