-- Validates `documents_kind_check`, which 0009 re-added NOT VALID with the
-- new kind `attachment`. Its own migration, so its own transaction:
-- VALIDATE CONSTRAINT takes only SHARE UPDATE EXCLUSIVE on `documents`, so
-- reads and writes go on while the existing rows are checked. Every existing
-- row passes: the new check accepts every kind the old one did.
ALTER TABLE catalog.documents VALIDATE CONSTRAINT documents_kind_check;
