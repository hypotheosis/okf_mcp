-- no-transaction
-- The keys and grants that expire, in expiry order (issue #1618): the hourly
-- coordination prune reads those that expired within
-- `[coordination] identity_idle_expiry` a page at a time, keyset by
-- `(expires_at, id)` (`keys::ENDED_EXPIRED_SQL`). See 0061 for the revoked
-- side and for why the build is CONCURRENTLY in a file of its own.
CREATE INDEX CONCURRENTLY IF NOT EXISTS api_keys_expires
    ON api_keys (expires_at, id) WHERE expires_at IS NOT NULL;
