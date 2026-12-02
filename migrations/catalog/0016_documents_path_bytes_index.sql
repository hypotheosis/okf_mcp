-- no-transaction
-- A folder's documents by path prefix in byte order (issue #1378): the
-- attachment reads (`store::documents::attachments_under`) list the
-- manifests under `<stem>.files/`. A prefix is a range in byte order
-- (`COLLATE "C"`) whatever the database's own collation, and the primary key
-- `(catalog_id, path)` is in the database's collation, so it cannot serve
-- that range. A partial index: the reads want live rows only.
--
-- Built CONCURRENTLY so publishes keep writing `documents` while it builds;
-- that cannot run in a transaction, hence `no-transaction` above (it must be
-- the file's first line), and the file holds this one statement only. A
-- build that failed part-way leaves an INVALID index; `db::migrate` drops it
-- before the migrations run, so the retry builds it again.
CREATE INDEX CONCURRENTLY IF NOT EXISTS documents_live_path_bytes
    ON catalog.documents (catalog_id, path COLLATE "C")
    WHERE deleted_at IS NULL;
