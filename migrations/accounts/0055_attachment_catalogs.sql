-- Attachment columns on `catalogs` (attachments plan, Task 3), alone in its
-- file so the lock is not held while any other table is waited for (see 0054).
--
-- `catalogs.bucket` names the bucket a catalog's bytes go to; every existing
-- catalog gets `default`. It has no foreign key on purpose: the `default` row
-- does not exist yet when this runs, and startup refuses to serve if any
-- `catalogs.bucket` names no row. `attachment_quota` is a per-catalog override
-- of the server's default quota in bytes (NULL: use the default).
--
-- Locks: `ADD COLUMN` with a constant default or none is metadata-only on
-- PostgreSQL 11 and later (no scan, no rewrite). The quota CHECK is added NOT
-- VALID so `catalogs` is not scanned under the ACCESS EXCLUSIVE lock; 0057
-- validates it. It passes on every existing row: every `attachment_quota` is NULL.
ALTER TABLE catalogs ADD COLUMN bucket text NOT NULL DEFAULT 'default';
ALTER TABLE catalogs ADD COLUMN attachment_quota bigint;
ALTER TABLE catalogs ADD CONSTRAINT catalogs_attachment_quota_check
    CHECK (attachment_quota >= 0) NOT VALID;
