-- no-transaction
-- The keys and grants with no user (issue #1249): `okf-mcp unassigned` and
-- `GET /unassigned` list them with `WHERE user_id IS NULL`. Only rows from
-- before migration 0009 are in it, so this partial index stays tiny while
-- the table grows, and the listing reads it instead of every key. The one
-- column is the creation time, which is bounded (8 bytes), unlike a name,
-- actor or id.
--
-- Built CONCURRENTLY, as 0025 and 0046 do, so replicas still serving keep
-- writing while it builds. That cannot run in a transaction, hence
-- `no-transaction` above (it must be the file's first line), and the file
-- holds this one statement only. A build that failed part-way leaves an
-- INVALID index; `db::migrate` drops it before the migrations run, so the
-- retry builds it again (`IF NOT EXISTS` would otherwise keep it).
CREATE INDEX CONCURRENTLY IF NOT EXISTS api_keys_unassigned
    ON api_keys (created_at) WHERE user_id IS NULL;
