# Issue #1031: the console's Stores page

## Added
- A **Stores** page in the console (Administer group, `src/http/ui/js/pages/stores.js`): the list of
  stores with location, credential kind and reference, creation time, default marker, catalog
  count and pinned teams; Add a store (with the server's connection check shown, never a host,
  port or credential); Set default; Pin and Unpin a team.
- `pinned_team_names` in each store of `GET /api/v1/stores` (the sorted names of the teams pinned
  to it), which the page needs to list and unpin them. `pinned_teams` is now its length.
- UI end-to-end journeys in `tests/ui_e2e/stores.rs`: the list with no credential on the page, an
  Add that succeeds and one the check refuses, Set default, Pin and Unpin, a refused pin, and an
  admin that does not reach every catalog.
- Parity rows for `stores list|add|set-default|pin|unpin` in `docs/operations.md`, checked by
  `tests/admin_parity.rs`.

## Changed
- The console's sidebar lists Stores after Teams.
- `docs/operations.md`: a "The Stores page" section under Catalog stores, the parity table and
  the `GET /api/v1/stores` reference.

## Notes
- Separate stores are not gated by any server setting (the `stores add` help text saying they are
  refused until enabled is out of date), so the page shows no such state.
- All writes on the page share one pending key, so while one runs every control is disabled.
