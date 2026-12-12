-- Coordination identity is the credential (issue #1618), 2 of 3: validates
-- the foreign key 0022 added NOT VALID. Its own migration, so its own
-- transaction: VALIDATE CONSTRAINT takes only SHARE UPDATE EXCLUSIVE on
-- `coord_mentions` (and ROW SHARE on `coord_sessions`), so reads and writes
-- go on while the existing rows are checked.
ALTER TABLE catalog.coord_mentions VALIDATE CONSTRAINT coord_mentions_target_session_id_fkey;
