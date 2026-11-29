-- no-transaction
-- The revisions that still have no person, by changeset (issue #1054, the
-- application-side backfill `store::revision_users`). Its daily probe asks
-- "does this changeset have a revision with no user?", and its updates pick
-- those revisions: without this index both read every revision of the
-- changeset to check `user_id`, so a store that is fully backfilled still
-- paid for every revision each day. A partial index: a revision with a
-- person, or with no changeset (an import), has no entry, so it is as small
-- as the revisions the backfill cannot or has not yet resolved, and it
-- shrinks as the backfill fills them. A publish that records no person (a
-- key no user owns) adds one entry per revision it writes.
--
-- Built CONCURRENTLY, as 0005 does, so publishes keep writing `revisions`
-- while it builds. That cannot run in a transaction, hence
-- `no-transaction` above (it must be the file's first line), and the file
-- holds this one statement only. A build that failed part-way leaves an
-- INVALID index; `db::migrate_store` drops it before the migrations run, so
-- the retry builds it again (`IF NOT EXISTS` would otherwise keep it).
CREATE INDEX CONCURRENTLY IF NOT EXISTS revisions_changeset_unset
    ON catalog.revisions (changeset_id)
    WHERE user_id IS NULL AND changeset_id IS NOT NULL;
