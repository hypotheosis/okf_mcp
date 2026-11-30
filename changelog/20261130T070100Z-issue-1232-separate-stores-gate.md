# A real gate on adding a separate store: the `separate_stores` setting (#1232)

`okf-mcp stores add --help` said "Separate stores are refused until they are
enabled", but nothing refused them or held a setting that enabled them (the
refusal was the temporary `placement::refuse_host_stores_until_task_20` of the
catalog stores plan, removed in M21.20). The decision on the issue was
"implement the gate".

## Added
- The runtime setting `separate_stores` (boolean, default off), a
  `SettingKey` beside `password_sign_in`. Stored in `server_settings` as a JSON
  boolean, read through `Settings`, edited with `okf-mcp settings set
  separate_stores on|off`, `PUT /api/v1/settings/separate_stores` and the
  Settings page, audited like every setting. No config-file key, and no
  migration (`server_settings.key` is free text).
- `settings::require_separate_stores`: refuses with `OkfError::Refused` (HTTP
  409) while the setting is off, naming the setting and the command that turns
  it on. `POST /api/v1/stores` and `okf-mcp stores add` call it before they
  touch the new database. Both read `separate_stores` from the database at
  the time of the add, never from the settings cache (which can lag a change
  by `credential_ttl` and keeps its value when a reload fails). If the read
  fails the API refuses the add (409, "could not be read; try again"), and
  the CLI fails with the database error.
- `GET /api/v1/stores` answers `separate_stores`, the setting's state, from
  the settings cache, so the flag on the Stores page can lag a change briefly;
  the add itself is exact.
- A regression test warms the cache, changes the stored value directly (as a
  lost notification would leave it) and checks the add follows the database
  in both directions.
- The Stores page shows the state and disables the Add form while it is off,
  pointing at Settings.
- Tests: the setting's round trip; the API and CLI refusal and allowed path;
  registered stores still serving (set default, catalog read, `catalog create
  --store`) with the setting off; the Stores page in both states, with the
  no-credential scan on each.

## Changed
- The `StoresCommand` doc comment and the `stores add` help now say that a
  catalog's store is chosen by `catalog create --store`, else by placement
  (#1032), and what the gate covers.
- `docs/operations.md`: "Catalog stores", "Adding a store", "Catalog stores
  API", the settings list, and a new upgrade note.
- Existing tests that add a store through the API, the CLI or the form turn
  the setting on in their setup.

## Choices (pgrace can override each)
1. A runtime setting `separate_stores`, with no `[auth]` config key.
2. Default off, matching "refused until they are enabled".
3. The gate refuses only adding a store of location `host`. Registered stores,
   their catalogs, `set-default`, `pin`, `unpin` and `catalog create --store`
   are never gated, so turning it off cannot cut off a live store.
4. The Stores page shows the state read-only and points at Settings.
5. 409 (`Refused`) for the refusal, as the other administrative refusals.
6. Upgrade: a deployment starts with the gate off; the separate stores it has
   keep working, and only new adds are refused.

## Notes
- No production path adds a store without a person: only `okf-mcp stores add`
  and `POST /api/v1/stores` call `stores::add`; tests and fixtures that call
  `stores::add` or insert `stores` rows directly are not gated.
