-- no-transaction
-- One user's keys and grants in the same order (issue #1081): `GET /me/keys`,
-- `GET /me/grants` and `GET /users/{name}` page one user's credentials, so a
-- page reads a range of this index. Partial, like `api_keys_user_id`: a
-- credential with no user is never listed by user. The name and actor are cut
-- to 128 characters, as in 0047, so no row is too big for an entry.
--
-- Built CONCURRENTLY, as 0025 and 0046 do, so replicas still serving keep
-- writing while it builds. That cannot run in a transaction, hence
-- `no-transaction` above (it must be the file's first line), and the file
-- holds this one statement only. A build that failed part-way leaves an
-- INVALID index; `db::migrate` drops it before the migrations run, so the
-- retry builds it again (`IF NOT EXISTS` would otherwise keep it).
CREATE INDEX CONCURRENTLY IF NOT EXISTS api_keys_user_page
    ON api_keys (user_id, left(name, 128), left(actor, 128), created_at, id)
    WHERE user_id IS NOT NULL;
