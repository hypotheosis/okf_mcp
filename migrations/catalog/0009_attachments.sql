-- Concept attachments (attachments plan, Task 3).
--
-- A new document kind `attachment` (a manifest at `<concept>.files/<name>`),
-- the inventory of content-addressed blobs, their extracted text, and the
-- upload intents that make an upload crash-safe.
--
-- Readiness (decision P9): `catalog_state.attachments_ready_at` is NULL for
-- every existing catalog, so this migration reads no document path and no
-- existing `.files/` content is reinterpreted. A catalog becomes ready only
-- through code (Task 7). `attachment_manifest` marks content that was written
-- with attachment authority, so a revision from before readiness is never
-- restored as a manifest.
--
-- Locks: every `ADD COLUMN` here has a constant default or none, which is
-- metadata-only (no scan, no rewrite). The `documents_kind_check` swap is
-- NOT VALID, so `documents` is not scanned under the ACCESS EXCLUSIVE lock
-- the DROP and ADD take; 0010 validates it. The new tables are empty.
-- Replicas of the release before this one keep running: they write only the
-- four old kinds and never name the new columns.
ALTER TABLE catalog.catalog_state ADD COLUMN attachments_ready_at timestamptz;
ALTER TABLE catalog.changeset_entries
    ADD COLUMN attachment_manifest boolean NOT NULL DEFAULT false;
ALTER TABLE catalog.revisions
    ADD COLUMN attachment_manifest boolean NOT NULL DEFAULT false;

ALTER TABLE catalog.documents DROP CONSTRAINT documents_kind_check;
ALTER TABLE catalog.documents ADD CONSTRAINT documents_kind_check
    CHECK (kind = ANY (ARRAY['concept','index','log','machinery','attachment'])) NOT VALID;

CREATE TABLE catalog.attachment_blobs (
    catalog_id   bigint NOT NULL REFERENCES catalog.catalog_state (id) ON DELETE CASCADE,
    sha256       bytea NOT NULL CHECK (length(sha256) = 32),
    size         bigint NOT NULL CHECK (size >= 0),
    created_at   timestamptz NOT NULL,
    published_at timestamptz,
    -- New on insert, kept by the ingest upsert of an existing row; purge deletes the
    -- row, so re-uploaded bytes get a new value.
    incarnation  uuid NOT NULL,
    PRIMARY KEY (catalog_id, sha256)
);
CREATE INDEX attachment_blobs_unpublished ON catalog.attachment_blobs (created_at)
    WHERE published_at IS NULL;

CREATE TABLE catalog.attachment_text (
    catalog_id bigint NOT NULL,
    sha256     bytea NOT NULL,
    text       text NOT NULL,
    tsv        tsvector GENERATED ALWAYS AS (to_tsvector('simple', text)) STORED,
    PRIMARY KEY (catalog_id, sha256),
    FOREIGN KEY (catalog_id, sha256)
        REFERENCES catalog.attachment_blobs (catalog_id, sha256) ON DELETE CASCADE
);
CREATE INDEX attachment_text_tsv ON catalog.attachment_text USING gin (tsv);

CREATE TABLE catalog.attachment_uploads (
    id           uuid PRIMARY KEY,
    catalog_id   bigint NOT NULL REFERENCES catalog.catalog_state (id) ON DELETE CASCADE,
    changeset_id bigint REFERENCES catalog.changesets (id) ON DELETE SET NULL,
    sha256       bytea,
    -- Captured text and the sniffed type, set with sha256 (P4 step 2), so a
    -- prepared file carries no text in memory until finalize moves it into
    -- attachment_text.
    captured_text text,
    media_type_sniffed text,
    -- Set by finalize; the row then only inventories tmp/{id} until its
    -- versions are deleted (P4 step 4).
    finalized_at timestamptz,
    created_at   timestamptz NOT NULL
);
CREATE INDEX attachment_uploads_created ON catalog.attachment_uploads (created_at);
