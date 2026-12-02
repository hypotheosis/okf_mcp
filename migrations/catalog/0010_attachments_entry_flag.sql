-- Concept attachments, 2 of 7 (one table's lock only; see 0009).
--
-- `attachment_manifest` marks an entry that was staged with attachment
-- authority, so a revision from before readiness is never restored as a
-- manifest.
ALTER TABLE catalog.changeset_entries
    ADD COLUMN attachment_manifest boolean NOT NULL DEFAULT false;
