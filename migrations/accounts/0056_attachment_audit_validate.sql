-- Validates what 0054 and 0055 added NOT VALID: the foreign key from
-- `stores.bucket` to `buckets`, the CHECK on `catalogs.attachment_quota`, and
-- the two audit CHECKs. Its own migration, so its own transaction: VALIDATE
-- CONSTRAINT takes only SHARE UPDATE EXCLUSIVE on the table it scans (plus
-- ROW SHARE on `buckets`), so reads and writes go on while the existing rows
-- are checked, as in 0039. Every existing row passes: no store has a bucket,
-- no catalog has a quota override, and none has the new audit target kind.
ALTER TABLE stores VALIDATE CONSTRAINT stores_bucket_fkey;
ALTER TABLE catalogs VALIDATE CONSTRAINT catalogs_attachment_quota_check;
ALTER TABLE audit_entries VALIDATE CONSTRAINT audit_entries_target_kind_check;
ALTER TABLE audit_entries VALIDATE CONSTRAINT audit_entries_target_shape;
