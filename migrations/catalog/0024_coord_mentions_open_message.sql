-- no-transaction
-- Coordination identity is the credential (issue #1618), 3 of 3: the
-- unacknowledged mentions in message order, for the prune step that deletes
-- those older than `[coordination] mention_retention`
-- (`store::coord::mentions::PRUNE_SQL`). Message ids rise with their
-- `created_at`, so the oldest open mentions come first and a batch stops at
-- its limit; open mentions are few (bounded by the retention), unlike
-- messages, which live as long as their room.
--
-- Built CONCURRENTLY so posts keep writing `coord_mentions` while it builds;
-- that cannot run in a transaction, hence `no-transaction` above (it must be
-- the file's first line), and the file holds this one statement only. A
-- build that failed part-way leaves an INVALID index; `db::migrate` drops it
-- before the migrations run, so the retry builds it again.
CREATE INDEX CONCURRENTLY IF NOT EXISTS coord_mentions_open_message
    ON catalog.coord_mentions (message_id) WHERE acknowledged_at IS NULL;
