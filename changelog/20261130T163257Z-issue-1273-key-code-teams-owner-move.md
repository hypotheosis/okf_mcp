# Issue 1273: key_teams and code_teams check a moved catalog owner

## Cause

Issue #421 (PR #1272) made `audit::catalog_teams` and `set_owner` probe a
catalog owner's personal user row `FOR KEY SHARE NOWAIT`
(`require_team_person_locked`) and rerun on a moved owner. `audit::key_teams`
and `audit::code_teams` still resolved owners with the SQL function
`audit_team_ref(c.owner_team_id)` over `catalogs`, which takes the person's
user row `FOR KEY SHARE` and waits for it. A key, code or grant written
while a transfer made another user the owner reached that row after its
catalog lock (a grant's foreign key holds the catalog `FOR KEY SHARE`),
against the order every writer keeps (users, then catalogs).

## Reachable: proved by forced interleaving

Three tests in `src/store/catalogs_owner_race_tests.rs` (key creation, code
creation, code redemption) hold an uncommitted transfer that has the catalog
`FOR UPDATE`, a deletion that holds the new owner's user row `FOR UPDATE`,
queue the writer behind the transfer (seen in `pg_locks`), commit the
transfer, then ask for the catalog as the deletion would. Without the fix
Postgres aborts the writer as a deadlock (`Busy`); the three failed before
the change.

## Changed

- `src/store/audit.rs`: `resolve_owner_teams` (new, private) probes each
  personal owner (`require_team_person_locked`), resolves it and returns the
  distinct references in id order. `catalog_teams`, `key_teams` and
  `code_teams` all use it, so the three cannot drift. A held owner is the
  retryable `OWNER_MOVED` busy.
- The functions that own a transaction and call `key_teams` or `code_teams`
  now run through `audit::restart_on_owner_move`, each split into the
  wrapper and a `_once` attempt as in #1272: `keys::create_with_id`,
  `create_self_issued`, `set_maintenance_report_with`, `revoke_with`,
  `revoke_if_idle`, `assign_user_by_id`, `assign_user_target`;
  `oauth::codes::create`, `revoke`, `redeem`; `oauth::grants::create_self_issued`;
  `oauth::grant_edit::set_own_catalogs`. `grant_with` and `ungrant_with`
  already were. A busy after 3 attempts is the existing retryable `Busy`.
- `tools/agentic/lessons.md`: the audit lock-order rule names the three
  resolvers and how a grant's catalog lock queues.

## Tests

- `catalogs_owner_race_tests.rs`: the three interleavings above.
- `audit::tests::key_and_code_teams_refuse_a_personal_owner_held_by_another_change`:
  a held personal owner is refused at once (lock timeout as the failure,
  not a hang), a shared owner is not.
- Removing the probe from `resolve_owner_teams` fails all of these (and the
  #1272 tests, which share the resolver); restoring it passes.

## Not covered by a forced interleaving

The revoke, assign, maintenance-report and grant-edit paths have no point
where the writer can be queued between its people lock and its entry, so
their wrappers are covered by the shared probe test and the restart tests,
not by their own race.
