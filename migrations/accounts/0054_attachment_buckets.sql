-- Attachment buckets (attachments plan, Task 3).
--
-- `buckets` is the registry of places attachment bytes live: an S3-compatible
-- bucket or a directory. The row named `default` is seeded at startup from
-- configuration (Task 6), after migrations, so this file inserts nothing.
-- `backend`, `bucket`, `prefix` and `root` are immutable while a catalog or a
-- store names the row (decision P7); that rule is enforced by the code that
-- changes a row, not here.
--
-- `stores.bucket` is an optional per-store bucket override (NULL: the catalog's
-- own bucket decides). `catalogs.bucket` names the bucket a catalog's bytes
-- go to; every existing catalog gets `default`. It has no foreign key on
-- purpose: the `default` row does not exist yet when this runs, and startup
-- refuses to serve if any `catalogs.bucket` names no row. `attachment_quota`
-- is a per-catalog override of the server's default quota in bytes (NULL: use
-- the default).
--
-- Locks: the new table is empty. `ADD COLUMN` with a constant default or no
-- default is metadata-only on PostgreSQL 11 and later, so neither `stores`
-- nor `catalogs` is scanned or rewritten; the `stores.bucket` foreign key has
-- nothing to check (every value is NULL).
CREATE TABLE buckets (
    name             text PRIMARY KEY CHECK (name ~ '^[a-z0-9-]{1,63}$'),
    backend          text NOT NULL CHECK (backend IN ('s3', 'filesystem')),
    bucket           text,
    region           text,
    endpoint         text,
    public_endpoint  text,
    force_path_style boolean NOT NULL DEFAULT false,
    root             text,
    download         text NOT NULL CHECK (download IN ('presign', 'proxy')),
    prefix           text NOT NULL DEFAULT '',
    credential       text NOT NULL DEFAULT 'default-chain',
    created_at       timestamptz NOT NULL,
    updated_at       timestamptz NOT NULL,
    CONSTRAINT buckets_backend_shape CHECK (CASE backend
        WHEN 's3' THEN bucket IS NOT NULL AND root IS NULL
        ELSE root IS NOT NULL AND bucket IS NULL AND download = 'proxy' END)
);
ALTER TABLE stores ADD COLUMN bucket text REFERENCES buckets (name);
ALTER TABLE catalogs ADD COLUMN bucket text NOT NULL DEFAULT 'default';
ALTER TABLE catalogs ADD COLUMN attachment_quota bigint CHECK (attachment_quota >= 0);
