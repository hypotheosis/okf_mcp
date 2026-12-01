-- no-transaction
-- The last time each key or grant was given to a user (issue #1054): the
-- revision-user backfill (`store::revision_users`) credits a revision to a
-- key's user only if it was made after the key's last `key.user_assigned`
-- entry, and asks for those entries by credential, 200 keys at a time.
-- `audit_entries` has no index by target credential, so without this each
-- round would scan the whole log. A partial index: only these entries, which
-- an operator makes by hand, so it stays small.
--
-- Built CONCURRENTLY, as 0025 does, so replicas still serving keep writing
-- audit entries while it builds. That cannot run in a transaction, hence
-- `no-transaction` above (it must be the file's first line), and the file
-- holds this one statement only. A build that failed part-way leaves an
-- INVALID index; `db::migrate` drops it before the migrations run, so the
-- retry builds it again (`IF NOT EXISTS` would otherwise keep it).
CREATE INDEX CONCURRENTLY IF NOT EXISTS audit_entries_key_assigned
    ON audit_entries (target_credential_ref, at)
    WHERE action = 'key.user_assigned';
