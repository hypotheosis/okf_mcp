-- The durable record of an admin attachment purge (attachments plan Task 15,
-- spec Decision 23). A purge commits in a catalog store, while its account
-- audit entry and the owners' mail commit in this database; a crash between
-- the two would lose the notice for good, because a retry finds the catalog
-- through `attachment_blobs`, which the purge deletes. So the request is
-- written here first, and each step of it (discovery, purge, notice) is a
-- column that housekeeping resumes from.
--
-- All three tables are new and empty, and reference only each other: no
-- existing table is locked. `catalog_id` and `store` name rows of other
-- tables without a foreign key on purpose: a catalog or a store can go while
-- a request is open, and the request must still be able to finish.
CREATE TABLE attachment_admin_purges (
    id           uuid PRIMARY KEY,
    -- Who asked, as the audit entry names them when a resumed step writes it
    -- (never a secret: a key id, a user id, a label).
    actor        jsonb NOT NULL,
    reason       text NOT NULL CHECK (char_length(reason) BETWEEN 1 AND 500),
    -- The bytes to purge. A request by path resolves the digest first, and
    -- resumption never reads the path again.
    sha256       bytea NOT NULL CHECK (length(sha256) = 32),
    -- Set only for a request by path: the one catalog, and the path as given.
    catalog_id   bigint,
    path         text,
    created_at   timestamptz NOT NULL,
    completed_at timestamptz,
    -- When housekeeping last picked the request up. The resumption pass takes
    -- a bounded batch, least recently attempted first, so requests that stay
    -- open (a store that is down) cannot starve the later ones.
    last_attempt_at timestamptz,
    CONSTRAINT attachment_admin_purges_path_shape CHECK ((catalog_id IS NULL) = (path IS NULL))
);
-- The resumption task reads the open requests.
CREATE INDEX attachment_admin_purges_open ON attachment_admin_purges (created_at)
    WHERE completed_at IS NULL;

-- One row per store to search; `discovered_at` is set once its catalogs are
-- recorded as targets, so an unreachable store keeps the request open.
CREATE TABLE attachment_admin_purge_stores (
    purge_id      uuid NOT NULL REFERENCES attachment_admin_purges (id) ON DELETE CASCADE,
    store         text NOT NULL,
    discovered_at timestamptz,
    PRIMARY KEY (purge_id, store)
);

-- One row per catalog holding the digest: `purged_at` once the catalog's
-- receipt exists, `notified_at` once the account audit entry is written and
-- the owners' mail is queued (both in one transaction).
CREATE TABLE attachment_admin_purge_targets (
    purge_id    uuid NOT NULL REFERENCES attachment_admin_purges (id) ON DELETE CASCADE,
    catalog_id  bigint NOT NULL,
    store       text NOT NULL,
    purged_at   timestamptz,
    notified_at timestamptz,
    PRIMARY KEY (purge_id, catalog_id)
);
