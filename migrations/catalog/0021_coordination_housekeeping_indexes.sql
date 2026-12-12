-- Indexes for coordination housekeeping (agent coordination plan Task 10).
-- `sessions::prune`, `rooms::auto_archive` and `rooms::purge_archived` select
-- store-wide batches ordered by a timestamp, with no catalog predicate.
-- Migration 0020's indexes all lead with `catalog_id`, so each small batch
-- would scan and sort the store's whole table, and `LIMIT` would bound only the
-- writes. These serve those statements directly. The catalog-led indexes stay:
-- the tools' own queries filter by catalog.
--
-- Plain CREATE INDEX in the migration's transaction: the tables come from
-- 0020 and are small, so the SHARE lock lasts a moment.
CREATE INDEX coord_sessions_last_seen
    ON catalog.coord_sessions (last_seen);
CREATE INDEX coord_rooms_idle
    ON catalog.coord_rooms (last_message_at) WHERE archived_at IS NULL;
CREATE INDEX coord_rooms_archived
    ON catalog.coord_rooms (archived_at) WHERE archived_at IS NOT NULL;
