-- Coordination identity is the credential (issue #1618), 1 of 3.
--
-- An identity is now (catalog, user, credential, session_key): `credential`
-- is the digest of the API key's or OAuth grant's id
-- (`digest_token("credential", key_id)`, never the raw id), and
-- `session_key` is '' for the credential's default identity or the caller's
-- explicit `session` argument. The `Mcp-Session-Id` header no longer picks
-- the identity; `transport` only binds a connection to the identity it last
-- named, for the piggyback notice. Rows written before this migration have
-- no credential: they are never matched again and age out through
-- `[coordination] identity_idle_expiry`.
--
-- The old UNIQUE (catalog_id, user_id, session_key) goes: two credentials
-- of one user may now use the same `session` name. `coord_sessions` is
-- small (one row per identity), so its plain index builds hold the SHARE
-- lock for a moment, as in 0021. `ADD COLUMN` with no default is
-- metadata-only.
--
-- `noticed_abandoned_at` is the identity's watermark for mentions left on
-- the user's other, quiet identities (item 6): the latest "abandoned at"
-- time already announced, NULL when none was.
--
-- The foreign key from a mention to its target identity becomes
-- ON DELETE SET NULL, so an identity's unacknowledged mentions become
-- mentions of its user instead of vanishing. It is added NOT VALID, so the
-- existing rows are not scanned under the exclusive lock; 0023 validates it.
-- Every existing row passes: the old key enforced the same reference.
ALTER TABLE catalog.coord_sessions
    ADD COLUMN credential text,
    ADD COLUMN noticed_abandoned_at timestamptz,
    DROP CONSTRAINT coord_sessions_catalog_id_user_id_session_key_key;
CREATE UNIQUE INDEX coord_sessions_identity
    ON catalog.coord_sessions (catalog_id, user_id, credential, session_key);
-- The prune deletes a revoked or expired credential's identities in every
-- catalog of the store, by digest.
CREATE INDEX coord_sessions_credential
    ON catalog.coord_sessions (credential) WHERE credential IS NOT NULL;

ALTER TABLE catalog.coord_mentions
    DROP CONSTRAINT coord_mentions_target_session_id_fkey,
    ADD CONSTRAINT coord_mentions_target_session_id_fkey
        FOREIGN KEY (target_session_id) REFERENCES catalog.coord_sessions (id)
        ON DELETE SET NULL NOT VALID;
