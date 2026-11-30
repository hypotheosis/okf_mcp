# Issue 1242: take back the persons migration 0004 credited wrongly

## What was wrong

Catalog migration 0004 (issue #986) filled `revisions.user_id` on the `main`
store from the owner the changeset's key had on the day it ran. A revision
made before the key was given to that owner (no user then, or another user)
was credited to someone who did not make it. The #1054 backfill
(`src/store/revision_users.rs`) credits correctly, but only touches
`user_id IS NULL`, so those rows were never revisited.

## Added

- `migrations/catalog/0007_revisions_user_recredit.sql`: sets `user_id` back
  to null on a revision when all of these hold:
  - it has a person and a changeset;
  - it was made before 0003 added the column (so only 0004 could have
    written its person; a publish-time credit is never touched);
  - its changeset's key has a `key.user_assigned` audit entry later than the
    revision and at or before the time 0004 ran (so 0004 saw the key already
    given to its owner after the revision was made).
  It runs only where `public.api_keys` and the audit tables exist (the `main`
  store). It reports the count of revisions set back, when not zero, as a
  PostgreSQL warning, which sqlx logs at warn level (shown by the default
  stderr filter); no user ids.
- `src/housekeeping/revision_users_recredit_tests.rs`: a key given its user
  after the revision, a key moved from one user to another, a key assigned
  before the revision, a key with no assignment entry, a publish-time credit,
  an assignment made after 0004, a store with no account tables, a rerun, the
  documented measuring query, and the #1054 backfill run afterwards.
- `docs/operations.md`: "Upgrading to the release that corrects revision
  users", with the read-only measuring query to run before upgrading.

## Changed

- `src/housekeeping/revision_users_tests.rs`: ten test helpers are
  `pub(super)` so the new test file reuses them.
- `src/store/revision_users.rs`: the module doc names 0007.

## Notes

- Design: the audit entries live in the account database, but the `main`
  store is a schema in that database and 0004 already joins `public`
  tables there, so a catalog migration can read them. A migration is
  recorded in `catalog._sqlx_migrations` and runs under the migrator's
  advisory lock, so it runs once however many replicas start, and it needs
  no marker table, housekeeping task or ordering against the #1054 job.
  A store on a database of its own has no account tables, was never written
  by 0004, and is skipped by the existence check.
- The #1054 backfill does not re-credit a revision 0007 sets back: it is
  older than its key's last assignment, which that rule never credits. The
  rows stay without a user. Nobody is named for a revision they may not
  have made.
- The test is by time alone: a key that went from user A to B and back to A
  has A's earlier revisions set back although they were credited rightly. The
  rule errs towards showing no person.
- A key with no assignment entry before 0004's run is left alone: nothing
  shows 0004 was wrong. A key whose changeset `key_id` was cleared by store
  cleanup (key deleted) cannot be matched either.
- A revision whose `created_at` is within the clock skew between the
  application and the database of 0003's `installed_on` could be scoped
  wrongly; 0003 and 0004 were added in the same change (#986), so
  the window is seconds wide.
- Not run here: nothing that needs a deployed database. No CI behaviour is
  claimed by this entry.
