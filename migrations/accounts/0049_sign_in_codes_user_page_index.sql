-- no-transaction
-- One user's sign-in codes, newest first (issue #1081): `GET /users/{name}`
-- pages the codes by (created_at DESC, id), the order of
-- `store::oauth::codes::list`, so a page reads a range of this index. Partial,
-- like `sign_in_codes_user_id`. Every column is bounded: `user_id` is a
-- `users.id` and `id` a code's, and both have only ever been UUIDs Postgres
-- made (their columns' defaults since 0009 and 0008; nothing writes either),
-- so an entry is under 100 bytes.
--
-- Built CONCURRENTLY, as 0025 and 0046 do, so replicas still serving keep
-- writing while it builds. That cannot run in a transaction, hence
-- `no-transaction` above (it must be the file's first line), and the file
-- holds this one statement only. A build that failed part-way leaves an
-- INVALID index; `db::migrate` drops it before the migrations run, so the
-- retry builds it again (`IF NOT EXISTS` would otherwise keep it).
CREATE INDEX CONCURRENTLY IF NOT EXISTS sign_in_codes_user_page
    ON sign_in_codes (user_id, created_at DESC, id) WHERE user_id IS NOT NULL;
