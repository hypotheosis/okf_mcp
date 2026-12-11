# M24 Task 1: coordination migration and schema tests

## Added

- `migrations/catalog/0020_coordination.sql`: five `coord_*` tables
  (`coord_sessions`, `coord_rooms`, `coord_members`, `coord_messages`,
  `coord_mentions`) in the catalog store, all cascading from `catalog_state`;
  the live-room-name and per-connection partial unique indexes; and the
  `transport` column on sessions.
- `src/store/coord_migration_tests.rs`: schema tests for the tables, indexes
  and cascades, the live-room-name rule and the one-session-per-connection rule.
- `deleting_a_catalog_removes_its_coordination_rows` in
  `src/store/catalogs_delete_tests.rs`: a catalog's cleanup removes every
  `coord_*` row and leaves a neighbouring catalog's rows.

## Changed

- `undo_adoption` in `src/db.rs` drops the five tables (its comment now names coordination, 0020, after attachments, 0009 to 0019); the migrated-schema table list in `db::tests` names them too.
- The plan's migration gained one index, `coord_mentions_session`, on the
  cascading `target_session_id` key; the plan carries a dated correction.

## Notes

- Nothing reads or writes these tables yet; Tasks 3 onward do. No behaviour
  changes while `[coordination]` stays off.
