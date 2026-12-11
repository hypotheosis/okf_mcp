-- The foreign key from `attachment_purge_receipts.catalog_id` to
-- `catalog_state` (0017) has no index led by `catalog_id`: the primary key is
-- `(purge_id, catalog_id)`. Deleting a catalog cascades to its receipts, and
-- the cascade looks them up by `catalog_id`, so without this index each
-- catalog deletion scans the whole table (issue #1514). The other attachment
-- tables are keyed or indexed by `catalog_id` first (0013, 0014, 0018).
--
-- A plain CREATE INDEX, in the migration's transaction: only an admin purge
-- writes the table, and it holds one small row per purge and catalog, so the
-- SHARE lock lasts a moment and a purge that meets it just waits.
CREATE INDEX attachment_purge_receipts_catalog
    ON catalog.attachment_purge_receipts (catalog_id);
