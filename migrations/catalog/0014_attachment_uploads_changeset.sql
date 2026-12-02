-- Concept attachments, 6 of 7 (`changesets` is the only existing table
-- locked; see 0009).
--
-- An upload outlives its changeset: deleting a changeset (the prune of empty
-- ones) clears `changeset_id`. The partial index keeps that SET NULL from
-- scanning `attachment_uploads`, which holds only rows that name a changeset.
-- The table is empty, so the foreign key validates at once.
ALTER TABLE catalog.attachment_uploads ADD CONSTRAINT attachment_uploads_changeset_id_fkey
    FOREIGN KEY (changeset_id) REFERENCES catalog.changesets (id) ON DELETE SET NULL;
CREATE INDEX attachment_uploads_changeset ON catalog.attachment_uploads (changeset_id)
    WHERE changeset_id IS NOT NULL;
