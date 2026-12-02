-- The receipt of one catalog's part of an admin purge (attachments plan
-- Task 15). The purge writes it in the same transaction as the tombstone
-- rewrites, so a repeat of the same request finds it and purges nothing:
-- the catalog side is idempotent by request id, not by digest, and bytes
-- attached again after the first commit stay live. `report` is the bounded
-- `PurgeReport` (capped paths and revisions), which a resumed notice reuses.
-- The table is new and empty; its foreign key to `catalog_state` is the only
-- lock on an existing table, as for the other attachment tables.
CREATE TABLE catalog.attachment_purge_receipts (
    purge_id   uuid NOT NULL,
    catalog_id bigint NOT NULL REFERENCES catalog.catalog_state (id) ON DELETE CASCADE,
    report     jsonb NOT NULL,
    created_at timestamptz NOT NULL,
    PRIMARY KEY (purge_id, catalog_id)
);
