-- no-transaction
-- Every user's sign-in codes in one order (issue #1249): `GET /oauth/codes`
-- pages the codes of every user by (created_at DESC, id), the order of
-- `store::oauth::codes::list`, so a page reads a range of this index and
-- stops at its limit instead of reading and sorting every code. Not partial:
-- the listing has no user condition. Both columns are bounded (`id` has only
-- ever been a UUID Postgres made, as 0049 notes), so an entry is under 100
-- bytes. The reach filter (a scoped admin's catalogs) cannot be indexed; it
-- narrows rows the page walk reads in this order.
--
-- Built CONCURRENTLY, as 0025 and 0046 do, so replicas still serving keep
-- writing while it builds. That cannot run in a transaction, hence
-- `no-transaction` above (it must be the file's first line), and the file
-- holds this one statement only. A build that failed part-way leaves an
-- INVALID index; `db::migrate` drops it before the migrations run, so the
-- retry builds it again (`IF NOT EXISTS` would otherwise keep it).
CREATE INDEX CONCURRENTLY IF NOT EXISTS sign_in_codes_page
    ON sign_in_codes (created_at DESC, id);
