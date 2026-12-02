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
-- own bucket decides). The catalog columns follow in 0055.
--
-- Locks: each attachments migration holds the exclusive lock of one existing
-- table only, as 0037 and 0038 do, so a lock is never held while another
-- table's lock is waited for: this file locks `stores`, 0055 `catalogs`, 0056
-- `audit_entries`, and 0057 validates. The new table is empty. `ADD COLUMN`
-- with no default is metadata-only on PostgreSQL 11 and later, but a
-- constraint on a column of an existing table is not: validating it scans the
-- table under the lock of the ADD. So the `stores.bucket` foreign key is added
-- NOT VALID here (no scan) and 0057 validates it in a transaction of its own
-- (SHARE UPDATE EXCLUSIVE, and ROW SHARE on `buckets`), as 0036 to 0039 did.
-- It passes on every existing row: every `stores.bucket` is NULL.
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
ALTER TABLE stores ADD COLUMN bucket text;
ALTER TABLE stores ADD CONSTRAINT stores_bucket_fkey
    FOREIGN KEY (bucket) REFERENCES buckets (name) NOT VALID;
