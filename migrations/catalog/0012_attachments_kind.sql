-- Concept attachments, 4 of 7 (one table's lock only; see 0009).
--
-- A new document kind `attachment` (a manifest at `<concept>.files/<name>`).
-- The check is added NOT VALID, so `documents`, the hottest table, is not
-- scanned under the ACCESS EXCLUSIVE lock the DROP and ADD take; 0015
-- validates it.
ALTER TABLE catalog.documents DROP CONSTRAINT documents_kind_check;
ALTER TABLE catalog.documents ADD CONSTRAINT documents_kind_check
    CHECK (kind = ANY (ARRAY['concept','index','log','machinery','attachment'])) NOT VALID;
