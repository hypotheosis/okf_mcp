# The Stores no-credential scan runs in every state (#1231)

## Changed
- `tests/ui_e2e/stores.rs`: the credential scan (`EVERYTHING_SHOWN`) is one
  helper, `assert_no_credential`, and runs in every state of the Stores page
  instead of only the list view. It scans the page's text, every attribute and
  every field value for the store password and for a connection string
  (`postgres://`, `postgresql://`), and every toast the page-load watch
  (`watch_page_load`, #1238) recorded, so a toast that fades before a read is
  still checked.
- States now scanned: the list; a refused add whose reference variable is
  unset; a refused add whose reference resolves to the real password (the
  connection fails on port 1); a successful add; after Set default; after Pin
  and Unpin; a refused pin; a lesser admin's list; an add held in flight; and
  after that add completes.

## What each state may hold
- Fields hold what the admin typed (name, host, port, database, the reference's
  variable name) while a refusal keeps them for a correction, and are empty
  after a success. The password is never typed there ("Never type the password
  here"), so it is never allowed in a field.
- Toasts name the store ("Added store beta") or the team; none holds the
  password or a connection string.
- The location cells stay excluded from the page scan, as before (a database
  name may contain the password's letters).

## Notes
- No code under `src/` changed.
- Mutation check: appending the password to the refusal reason in
  `unreachable_refused` (`src/store/stores.rs`, reverted) made the
  refused-add journey fail with "a refused add (the reference's variable
  unset): the page shows the store password".
- Toast-only mutation: the same refusal reason with the password appended, the
  inline reason cut before it and every toast removed at once, so the page
  text never held it. The refused-add journey failed with "a refused add (the
  reference's variable unset): a toast shows the store password", through the
  watcher's toast record. Reverted; `src/` is unchanged against main.
- The check still covers the Stores page only; CLM-2736's statement says "any
  page".
