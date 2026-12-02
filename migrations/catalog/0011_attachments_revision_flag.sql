-- Concept attachments, 3 of 7 (one table's lock only; see 0009).
--
-- The same `attachment_manifest` marker on a revision.
ALTER TABLE catalog.revisions
    ADD COLUMN attachment_manifest boolean NOT NULL DEFAULT false;
