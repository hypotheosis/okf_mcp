# Issue #1032: choose the store when creating a catalog

## Added
- `POST /api/v1/catalogs` takes an optional `store`, and `okf-mcp catalog create` an optional
  `--store STORE`: the catalog goes on that store instead of its owner team's pin or the default
  store. Without it, placement is as before.
- `catalogs::create_in_on` (`create_in` with a requested store) and `placement::pinned` (the pin
  alone, split out of `placement::choose`).
- A Store picker in the console's New catalog form, shown to an admin that reaches every catalog
  only: `Default (STORE)` (the owner team's pin, else the default) and every store.
- `catalog.created` details: `store`, `explicit` and, for an explicit store, `overrode_pin`.
- Tests: API (placement fallbacks, explicit store and its audit entry, unknown store, lesser admins,
  provisioner), the store layer (recovery of a half-created catalog on the chosen store), the CLI
  flag, the audit owner view, and two console journeys (a chosen store; one request in flight).
- A parity row for `catalog create --store`.

## Changed
- The create-catalog form's fields and button are disabled together until the POST settles.
- Owners no longer see `store`, `explicit` or `overrode_pin` in `catalog.created` (a store is
  operator detail; `OWNER_REDACTED`).
- `docs/operations.md` (Placement, the CLI table, parity, audit actions, API reference, console),
  the catalog stores design (Decision 6, Testing) and plan Task 10 (a dated note).

## Notes
- Decisions taken as accepted on the issue: an explicit store wins over a team's pin; a provisioner
  key may not pass `store` (403, nothing written). An unknown store is 404, as
  `PUT /settings/default_store` answers; a malformed name is 422.
- Lock order: the team row, then the store row `FOR SHARE`, as `teams::set_store` takes them.
