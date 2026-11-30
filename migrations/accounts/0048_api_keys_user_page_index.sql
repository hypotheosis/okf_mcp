-- no-transaction
-- One user's keys and grants in the same order (issue #1081): `GET /me/keys`,
-- `GET /me/grants` and `GET /users/{name}` page one user's credentials, so a
-- page reads a range of this index. Partial, like `api_keys_user_id`: a
-- credential with no user is never listed by user. The name, actor and id
-- are cut to 128 characters and `md5(id)` comes last, as in 0047, so every
-- column of an entry is bounded. `user_id` is a `users.id`, and every one of
-- those has been a UUID Postgres made (the column's default since 0009;
-- nothing writes one), so the largest entry stays under 950 bytes.
--
-- Built CONCURRENTLY, as 0025 and 0046 do, so replicas still serving keep
-- writing while it builds. That cannot run in a transaction, hence
-- `no-transaction` above (it must be the file's first line), and the file
-- holds this one statement only. A build that failed part-way leaves an
-- INVALID index; `db::migrate` drops it before the migrations run, so the
-- retry builds it again (`IF NOT EXISTS` would otherwise keep it).
CREATE INDEX CONCURRENTLY IF NOT EXISTS api_keys_user_page
    ON api_keys (user_id, left(name, 128), left(actor, 128), created_at, left(id, 128),
                 md5(id))
    WHERE user_id IS NOT NULL;
