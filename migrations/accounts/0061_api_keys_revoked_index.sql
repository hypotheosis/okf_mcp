-- no-transaction
-- The revoked keys and grants, in revocation order (issue #1618): the hourly
-- coordination prune reads the credentials revoked within
-- `[coordination] identity_idle_expiry` a page at a time, keyset by
-- `(revoked_at, id)` (`keys::ENDED_REVOKED_SQL`), on every store's job and
-- whether or not coordination is enabled. Without this index each page would
-- scan the whole credential history, which only grows.
--
-- Built CONCURRENTLY, as 0051 does, so replicas still serving keep writing
-- while it builds. That cannot run in a transaction, hence `no-transaction`
-- above (it must be the file's first line), and the file holds this one
-- statement only. A build that failed part-way leaves an INVALID index;
-- `db::migrate` drops it before the migrations run, so the retry builds it
-- again (`IF NOT EXISTS` would otherwise keep it).
CREATE INDEX CONCURRENTLY IF NOT EXISTS api_keys_revoked
    ON api_keys (revoked_at, id) WHERE revoked_at IS NOT NULL;
