-- Gives back the persons migration 0007 took away although 0004 had
-- credited them rightly (issue #1308).
--
-- 0007 sets a revision's `user_id` back to null when its key has a
-- `key.user_assigned` audit entry later than the revision and at or before
-- 0004's `installed_on`, by time alone. A key that went from user A to user
-- B and back to A before 0004 ran had A's earlier revisions credited to A by
-- 0004, which was right, and 0007 cleared them as well. The
-- revision-user backfill (issue #1054) never credits a revision older than
-- its key's last assignment, so they would stay without a person for good.
--
-- The user who held a key at a revision's time is on the audit log: the
-- assignee of the key's last `key.user_assigned` entry at or before the
-- revision (`audit_entries.target_person_id`, whose `audit_people.user_id`
-- is the `users.id`). This gives back a revision's person when all of these
-- hold:
--
-- * it has no person now, and was made before 0003 added the column (the
--   revisions 0007 looks at);
-- * its key has a `key.user_assigned` entry after the revision and at or
--   before 0004's `installed_on` (the revisions 0007 cleared);
-- * the holder at the revision's time (above) is the same user as the
--   holder when 0004 ran (the assignee of the key's last entry at or before
--   0004's `installed_on`): 0004 then credited that user, rightly. A
--   revision whose holder then differs from the holder at 0004 stays null:
--   0004 credited someone else, and 0007 was right to clear it.
--
-- Erasure is respected. A user's deletion makes `audit_people.user_id` null
-- (`audit::forget_person`), and clears the key's `audit_credentials` id, so
-- an entry naming a forgotten user gives no user id and its revisions stay
-- null; a user who no longer exists in `users` is not credited either.
--
-- A revision that is null for another reason and fits all three conditions
-- is credited too: the audit log shows its key was held by that user when it
-- was made and when 0004 ran, so the credit is right.
--
-- Where it runs, and its lock, as for 0007: only where `public.api_keys`,
-- the audit tables and `public.users` exist (the `main` store); one UPDATE
-- (ROW EXCLUSIVE on `revisions`, which blocks neither reads nor inserts).
-- It is safe on stores where 0007 already ran, and on one that runs 0007
-- and this in the same start. A rerun changes nothing (the revisions it
-- matches have a person then).
--
-- The count of revisions given back is reported as a warning when it is not
-- zero (as 0007 does: sqlx shows a PostgreSQL warning at warn level), never
-- a user id.
DO $restore$
DECLARE
    column_added timestamptz;
    backfilled timestamptz;
    restored bigint;
BEGIN
    IF to_regclass('public.api_keys') IS NULL
       OR to_regclass('public.audit_entries') IS NULL
       OR to_regclass('public.audit_credentials') IS NULL
       OR to_regclass('public.audit_people') IS NULL
       OR to_regclass('public.users') IS NULL THEN
        RETURN;
    END IF;
    SELECT installed_on INTO column_added
      FROM catalog._sqlx_migrations WHERE version = 3;
    SELECT installed_on INTO backfilled
      FROM catalog._sqlx_migrations WHERE version = 4;
    IF column_added IS NULL OR backfilled IS NULL THEN
        RETURN;
    END IF;
    -- No scan of the whole assignment history, and none repeated per
    -- revision. `latest` is materialized on purpose: it looks each candidate
    -- key's last assignment up once, an index probe per key on
    -- `audit_entries_key_assigned` (accounts migration 0046:
    -- `target_credential_ref`, `at`, where the action is
    -- `key.user_assigned`), and holds one row per key. `held` probes the
    -- same index once per revision that can still qualify.
    WITH candidate_keys AS (
        SELECT DISTINCT cs.key_id
          FROM catalog.revisions v
          JOIN catalog.changesets cs ON cs.id = v.changeset_id
         WHERE v.user_id IS NULL
           AND v.created_at < column_added
    ),
    latest AS MATERIALIZED (
        SELECT k.key_id, c.id AS credential_ref, l.at, l.user_id
          FROM candidate_keys k
          JOIN public.audit_credentials c ON c.credential_id = k.key_id
          CROSS JOIN LATERAL (
              SELECT e.at, p.user_id
                FROM public.audit_entries e
                LEFT JOIN public.audit_people p ON p.id = e.target_person_id
               WHERE e.target_credential_ref = c.id
                 AND e.action = 'key.user_assigned'
                 AND e.at <= backfilled
               ORDER BY e.at DESC, e.id DESC LIMIT 1
          ) l
         WHERE l.user_id IS NOT NULL
    )
    UPDATE catalog.revisions r
       SET user_id = due.user_id
      FROM (
          SELECT v.catalog_id, v.path, v.revision, held.user_id
            FROM latest
            JOIN catalog.changesets cs ON cs.key_id = latest.key_id
            JOIN catalog.revisions v ON v.changeset_id = cs.id
            CROSS JOIN LATERAL (
                SELECT p.user_id
                  FROM public.audit_entries e
                  LEFT JOIN public.audit_people p ON p.id = e.target_person_id
                 WHERE e.target_credential_ref = latest.credential_ref
                   AND e.action = 'key.user_assigned'
                   AND e.at <= v.created_at
                 ORDER BY e.at DESC, e.id DESC LIMIT 1
            ) held
           WHERE v.user_id IS NULL
             AND v.created_at < column_added
             AND v.created_at < latest.at
             AND held.user_id = latest.user_id
             AND EXISTS (SELECT 1 FROM public.users u WHERE u.id = held.user_id)
      ) due
     WHERE r.catalog_id = due.catalog_id AND r.path = due.path
       AND r.revision = due.revision AND r.user_id IS NULL;
    GET DIAGNOSTICS restored = ROW_COUNT;
    IF restored > 0 THEN
        RAISE WARNING 'migration 0008 gave back the person of % revisions that 0007 set back although their key held the same user when they were made and when 0004 ran', restored;
    END IF;
END
$restore$;
