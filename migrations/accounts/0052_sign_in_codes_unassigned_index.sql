-- no-transaction
-- The sign-in codes with no user (issue #1249): `okf-mcp unassigned` and
-- `GET /unassigned` list them with `WHERE user_id IS NULL`, newest first. Only
-- rows from before migration 0009 are in this partial index, so it stays
-- tiny while the table grows. Both columns are bounded, as in 0049.
--
-- Built CONCURRENTLY, as 0025 and 0046 do, so replicas still serving keep
-- writing while it builds. That cannot run in a transaction, hence
-- `no-transaction` above (it must be the file's first line), and the file
-- holds this one statement only. A build that failed part-way leaves an
-- INVALID index; `db::migrate` drops it before the migrations run, so the
-- retry builds it again (`IF NOT EXISTS` would otherwise keep it).
CREATE INDEX CONCURRENTLY IF NOT EXISTS sign_in_codes_unassigned
    ON sign_in_codes (created_at DESC, id) WHERE user_id IS NULL;
