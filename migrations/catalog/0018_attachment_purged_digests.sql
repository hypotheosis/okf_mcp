-- The digests purged in the last few minutes (issue #1504). A presigned
-- download URL is signed over the blob's content-addressed key and the bucket
-- redeems it without asking the server, so bytes uploaded again under the same
-- key while an older URL is still valid would be served by it. Ingest refuses
-- a digest listed here until `PURGE_REUPLOAD_HOLD` has passed since `purged_at`.
--
-- The digest names erased content, so a row is kept only for that window: an
-- upload deletes the expired rows of the digests it locks, and the
-- `prune_attachments` housekeeping job deletes the rest. The table is new and empty; its foreign
-- key to `catalog_state` is the only lock on an existing table, as for the
-- other attachment tables.
CREATE TABLE catalog.attachment_purged_digests (
    catalog_id bigint NOT NULL REFERENCES catalog.catalog_state (id) ON DELETE CASCADE,
    sha256     bytea NOT NULL CHECK (length(sha256) = 32),
    purged_at  timestamptz NOT NULL,
    PRIMARY KEY (catalog_id, sha256)
);
CREATE INDEX attachment_purged_digests_purged_at
    ON catalog.attachment_purged_digests (purged_at);
