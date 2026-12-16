-- no-transaction
-- The change feed (issue #1676): a catalog's revisions after a generation,
-- in generation order (`history::changes_since`). A partial index: a
-- revision with no generation is never read through it.
--
-- Built CONCURRENTLY so publishes keep writing `revisions` while it builds;
-- that cannot run in a transaction, hence `no-transaction` above (it must be
-- the file's first line), and the file holds this one statement only. A
-- build that failed part-way leaves an INVALID index; `db::migrate` drops it
-- before the migrations run, so the retry builds it again.
CREATE INDEX CONCURRENTLY IF NOT EXISTS revisions_catalog_generation
    ON catalog.revisions (catalog_id, generation, path)
    WHERE generation IS NOT NULL;
