-- Validates what 0055 added NOT VALID: the two audit CHECKs. Its own
-- migration, so its own transaction: VALIDATE CONSTRAINT takes only SHARE
-- UPDATE EXCLUSIVE on the table it scans, so reads and writes go on while the
-- existing rows are checked, as in 0039. Every existing row passes: none has
-- the new target kind.
ALTER TABLE audit_entries VALIDATE CONSTRAINT audit_entries_target_kind_check;
ALTER TABLE audit_entries VALIDATE CONSTRAINT audit_entries_target_shape;
