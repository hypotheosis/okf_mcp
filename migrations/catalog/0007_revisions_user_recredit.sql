-- Takes back the persons migration 0004 wrote wrongly (issue #1242).
--
-- 0004 credited each past revision to the owner its changeset's key had
-- when 0004 ran. A revision made before the key was given to that owner
-- (the key had no user then, or belonged to another) was credited to
-- someone who did not make it. The application-side backfill
-- (`store::revision_users`, issue #1054) avoids this, but it only fills
-- null `user_id`s, so it never revisits what 0004 wrote.
--
-- This sets such a revision's `user_id` back to null; the backfill, which
-- runs daily, then credits what its rule allows (nothing, for a revision
-- made before the key's last assignment).
--
-- Which revisions: those 0004 probably credited to an owner who had not yet
-- held the key. The test is by time alone, so a key that went from A to B
-- and back to A also has its first-A-era revisions set back, although they
-- were credited rightly: the rule errs towards showing no person.
--
-- * Only a revision made before 0003 added the column
--   (`created_at < 0003's installed_on`). No publish could record a person
--   for it, so a person on it was written by 0004 (or by the backfill,
--   which follows the rule below and so is never undone). A revision made
--   from then on may carry a person recorded at publish time, which is
--   right, and is never touched.
-- * Its changeset's key has a `key.user_assigned` audit entry made after
--   the revision and at or before 0004's `installed_on`. Then 0004 saw the
--   key already given to its owner after the revision was made. An
--   assignment after 0004 ran cannot have changed what 0004 wrote, and is
--   not looked at: a revision credited to the owner 0004 saw, who held the
--   key when the revision was made, stays right when the key moves on. A
--   key with no assignment entry at all (given its user before the audit
--   log began, or its entries pruned) is left alone: nothing can show 0004
--   was wrong.
--
-- `public.api_keys` and the audit tables are account tables. Only the
-- account database holds them, so this runs only where they exist (the
-- `main` store, as for 0004); another store's database never had a person
-- written by 0004 and is not touched. If either of the two history rows is
-- missing nothing is changed.
--
-- The count of revisions set back is reported as a warning when it is not
-- zero (sqlx logs a PostgreSQL warning at warn level, which the default
-- stderr filter shows; a notice would be at info level and hidden), never a
-- user id.
--
-- Run once: a migration is recorded in `catalog._sqlx_migrations`, and
-- the migrator holds an advisory lock while it runs, so replicas starting
-- together run it once. A rerun changes nothing (the revisions it
-- matches have no person any more).
--
-- Lock: ROW EXCLUSIVE on `revisions` (what any UPDATE takes), which
-- blocks neither reads nor inserts. It is one statement and one
-- transaction, so it takes as long as the number of revisions it sets
-- back, and leaves dead row versions for autovacuum, as 0004 did.
DO $recredit$
DECLARE
    column_added timestamptz;
    backfilled timestamptz;
    reset bigint;
BEGIN
    IF to_regclass('public.api_keys') IS NULL
       OR to_regclass('public.audit_entries') IS NULL
       OR to_regclass('public.audit_credentials') IS NULL THEN
        RETURN;
    END IF;
    SELECT installed_on INTO column_added
      FROM catalog._sqlx_migrations WHERE version = 3;
    SELECT installed_on INTO backfilled
      FROM catalog._sqlx_migrations WHERE version = 4;
    IF column_added IS NULL OR backfilled IS NULL THEN
        RETURN;
    END IF;
    WITH assigned AS (
        SELECT c.credential_id AS key_id, max(e.at) AS at
          FROM public.audit_entries e
          JOIN public.audit_credentials c ON c.id = e.target_credential_ref
         WHERE e.action = 'key.user_assigned'
           AND e.at <= backfilled
         GROUP BY c.credential_id
    )
    UPDATE catalog.revisions r
       SET user_id = NULL
      FROM catalog.changesets cs
      JOIN assigned a ON a.key_id = cs.key_id
     WHERE r.changeset_id = cs.id
       AND r.user_id IS NOT NULL
       AND r.created_at < column_added
       AND r.created_at < a.at;
    GET DIAGNOSTICS reset = ROW_COUNT;
    IF reset > 0 THEN
        RAISE WARNING 'migration 0007 set back the person of % revisions credited by 0004 before their key was assigned', reset;
    END IF;
END
$recredit$;
