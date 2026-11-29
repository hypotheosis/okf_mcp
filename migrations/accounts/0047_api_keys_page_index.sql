-- no-transaction
-- The key listing's order (issue #1081): `GET /keys` pages every key by
-- (name, actor, created_at, id), the order of `store::keys::list`, so a page
-- reads a range of this index and stops at its limit instead of sorting the
-- whole table. `id` is unique, which makes the position unique.
--
-- The name and actor are cut to their first 128 characters (`left`, as
-- `store::keys::PAGE_PREFIX_CHARS`): both columns are unbounded text, and an
-- older server may have stored one so long that a whole-text entry would
-- exceed a B-tree entry's size and fail this build. Every name and actor in
-- use is shorter, so the order is the same.
--
-- Built CONCURRENTLY, as 0025 and 0046 do, so replicas still serving keep
-- writing while it builds. That cannot run in a transaction, hence
-- `no-transaction` above (it must be the file's first line), and the file
-- holds this one statement only. A build that failed part-way leaves an
-- INVALID index; `db::migrate` drops it before the migrations run, so the
-- retry builds it again (`IF NOT EXISTS` would otherwise keep it).
CREATE INDEX CONCURRENTLY IF NOT EXISTS api_keys_page
    ON api_keys (left(name, 128), left(actor, 128), created_at, id);
