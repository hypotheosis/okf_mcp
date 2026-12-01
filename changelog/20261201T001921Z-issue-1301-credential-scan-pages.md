# Issue 1301: scan every page that shows store data for a credential

## Added
- `the_catalogs_and_audit_pages_show_a_store_and_never_a_credential`
  (`tests/ui_e2e/stores.rs`): seeds a store and a catalog placed on it, then
  scans the Catalogs list, the Catalogs detail drawer, the New catalog drawer and the Audit log for the store
  password and a connection string.

## Changed
- `assert_no_credential` (with `EVERYTHING_SHOWN` and `CONNECTION_STRINGS`)
  moved from `tests/ui_e2e/stores.rs` to `tests/ui_e2e/harness.rs`, so any
  journey can use it. It now also leaves out the Catalogs page's store cell
  and drawer location, as it already left out the Stores page's location cell
  (a database name may contain the password's letters), but only from the
  password check: a connection string is looked for in the whole page,
  locations included (review of PR 1357).

## Notes
- Pages that render store-derived data: Stores (name, host, port, database,
  credential kind and reference, pins, counts), Catalogs for an admin (store
  name and location, the "cannot be reached" notice, the create picker) and
  Audit (`store.added`, `catalog.created`, `setting.default_store_changed`,
  `team.store_pinned`, with store names only). Settings shows only the
  `separate_stores` switch; Teams and Users show no store.
- A store's credential is never stored: the `stores` row holds only a
  reference, and `StoreUnavailable` answers with fixed text. The scan guards
  against a later change that echoes a value.
