-- Remembered OAuth consent (issue #1521): what a signed-in user approved on
-- the consent page for one client, so a later authorization by the same
-- client, with the same identity, can be answered without the page.
--
-- One row per (user, client): a new approval replaces the old one. The
-- `fingerprint` is a SHA-256 over the client's identity as it was when the
-- user saw the page (its kind, id, name, redirect URIs and whole metadata
-- document); a client whose identity changed finds no match and the page is
-- shown again. `catalogs` counts the catalog rows below, so a consent that
-- lost a catalog (a catalog deleted, softly or not) no longer covers what it
-- recorded and is not reused. `last_used_at` starts the idle period after
-- which a consent is forgotten (`oauth.idle_grant_revoke_after`).
--
-- Both tables are new and empty and reference existing tables only through
-- foreign keys that cascade, so no existing row is rewritten (adding a foreign
-- key takes a brief lock on the referenced table).
CREATE TABLE oauth_consents (
    id                 text PRIMARY KEY DEFAULT gen_random_uuid()::text,
    user_id            text NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    client_id          text NOT NULL REFERENCES oauth_clients (client_id) ON DELETE CASCADE,
    fingerprint        bytea NOT NULL CHECK (length(fingerprint) = 32),
    default_catalog_id bigint REFERENCES catalogs (id) ON DELETE SET NULL,
    catalogs           integer NOT NULL CHECK (catalogs > 0),
    created_at         timestamptz NOT NULL,
    last_used_at       timestamptz NOT NULL,
    CONSTRAINT oauth_consents_user_client UNIQUE (user_id, client_id)
);
-- Lets deleting a client, and pruning, find their consents.
CREATE INDEX oauth_consents_client_id ON oauth_consents (client_id);
CREATE INDEX oauth_consents_last_used_at ON oauth_consents (last_used_at);
-- Lets deleting a catalog find the consents whose default it clears.
CREATE INDEX oauth_consents_default_catalog_id ON oauth_consents (default_catalog_id)
    WHERE default_catalog_id IS NOT NULL;

CREATE TABLE oauth_consent_catalogs (
    consent_id text NOT NULL REFERENCES oauth_consents (id) ON DELETE CASCADE,
    catalog_id bigint NOT NULL REFERENCES catalogs (id) ON DELETE CASCADE,
    access     text NOT NULL CHECK (access IN ('read', 'write')),
    PRIMARY KEY (consent_id, catalog_id)
);
-- Lets deleting a catalog find the consents that name it.
CREATE INDEX oauth_consent_catalogs_catalog_id ON oauth_consent_catalogs (catalog_id);
