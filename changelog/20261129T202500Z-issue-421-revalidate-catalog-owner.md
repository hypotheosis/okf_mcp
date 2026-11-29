# Issue #421: a catalog change no longer waits for a new owner's user row under the catalog lock

## Cause

`audit::lock_people` names a catalog's owner by reading it before the change
locks the catalog. An ownership transfer (`catalogs::set_owner`) committing in
between made that read stale. The change then took the catalog row and its
audit entry resolved the new owner (`audit::catalog_teams`, and `set_owner`'s
own `audit_team_ref` of the old owner), which `FOR KEY SHARE`-locks the owner's
user row after the catalog. `users::delete` locks the user first and the
catalog after, so the two waited for each other and Postgres aborted one as a
deadlock (a retryable `Busy`). No data was lost; the order was wrong.

## Proof

`src/store/catalogs_owner_race_tests.rs` forces the interleaving with held
locks and `pg_locks` (no sleep): an uncommitted transfer holds the catalog row,
a user deletion holds the new owner's user row `FOR UPDATE`, the change reads
the old owner and queues for the catalog, the transfer commits, and the
deletion then asks for the catalog under a timeout. On the old code the change
was aborted as a deadlock (`Busy`) for `update_details`, `set_maintenance`,
`set_owner` and `delete`.

## Fixed

- `audit::catalog_teams` reads the owner team, then takes its personal
  person's user row `FOR KEY SHARE NOWAIT` (`audit::require_team_person_locked`)
  before resolving it. The row the change locked in `lock_people` is granted
  again at once, so this never waits in a correct run; a refusal means the
  owner moved after `lock_people` and the row is held against the change. It
  returns `Busy` instead of waiting under the catalog lock. `set_owner` does
  the same for the owner it replaces.
- `audit::restart_on_owner_move` runs such a change again, up to 3 attempts:
  the dropped transaction wrote nothing, and the next attempt's `lock_people`
  locks the new owner's user row before the catalog, in the order every writer
  keeps. After 3 the retryable `Busy` is returned.
- Restarted: `catalogs::{set_owner, update_details, set_maintenance, delete_on,
  recover}`, `ceiling::{change_member_access, entitle, unentitle}` (and their
  owner forms), `unlocks::{create, end}`, `keys::{grant_with, ungrant_with}`.
- Not restarted, `Busy` returned: `import` and `repair` (they take the catalog's
  files by value, so they cannot run twice), and the publish, discard and audited
  edit paths in `write.rs` and `mcp/changesets.rs`, whose account
  transaction belongs to their caller. Neither holds the catalog row when the
  entry's people are resolved (the entry is resolved on the account transaction
  before the store connection), so no cycle through the catalog exists there.
- `cleanups::discard_one` (a deleted key's open changesets) resolved the entry
  without locking its people; it now calls `audit::lock_people` first.
- `audit::key_teams` and the sign-in code's team resolver still resolve catalog
  owners without the `NOWAIT` check (the same class, untouched here).
- `tools/agentic/lessons.md` names the rule.
