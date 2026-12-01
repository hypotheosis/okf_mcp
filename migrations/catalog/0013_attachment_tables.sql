-- Concept attachments, 5 of 7.
--
-- The inventory of content-addressed blobs, their extracted text, and the
-- upload intents that make an upload crash-safe. The tables are new and empty.
-- Their foreign keys to `catalog_state` are the only lock on an existing
-- table here; `attachment_uploads.changeset_id` and its index follow in 0014,
-- so `changesets` is not locked in the same transaction.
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
    changeset_id bigint,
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
-- Deleting a catalog cascades to its uploads; without this index each
-- deletion scans the whole table.
CREATE INDEX attachment_uploads_catalog ON catalog.attachment_uploads (catalog_id);
