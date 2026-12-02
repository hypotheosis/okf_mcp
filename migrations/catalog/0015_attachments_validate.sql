-- Concept attachments, 7 of 7: validates the kind check 0012 added NOT VALID.
-- Its own migration, so its own transaction: VALIDATE CONSTRAINT takes only
-- SHARE UPDATE EXCLUSIVE, so reads and writes of `documents` go on while the
-- existing rows are checked. Every existing row passes: none has the new kind.
ALTER TABLE catalog.documents VALIDATE CONSTRAINT documents_kind_check;
