-- no-transaction
-- The restricted catalogs (`member_access = 'none'`) of a team, by name (issue
-- #1345): an owner of a shared team lists them a page at a time to manage
-- their sharing (`store::catalogs::restricted_owned_page`), never reading
-- every catalog the team owns. The complement of `catalogs_member_reach`
-- (migration 0025), which holds the catalogs that give members something.
-- Names are in byte order (`COLLATE "C"`) whatever the database's collation,
-- as in `catalogs_member_reach_bytes` (migration 0027): the page is merged
-- with the reached catalogs' in byte order.
-- Built CONCURRENTLY, one statement in a non-transactional migration, for the
-- reasons `0025_catalogs_member_reach.sql` gives.
CREATE INDEX CONCURRENTLY IF NOT EXISTS catalogs_member_none
    ON catalogs (owner_team_id, name COLLATE "C") WHERE member_access = 'none';
