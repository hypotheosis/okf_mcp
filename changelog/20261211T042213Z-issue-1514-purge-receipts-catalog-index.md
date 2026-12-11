# Index attachment_purge_receipts by catalog_id (#1514)

The primary key of `attachment_purge_receipts` is `(purge_id, catalog_id)`, so
the cascade from `catalog_state` (a catalog cleanup) found a catalog's
receipts by scanning the whole table, even for a catalog with none.

- Catalog migration `0019_attachment_purge_receipts_catalog_index.sql` adds
  `attachment_purge_receipts_catalog` on `(catalog_id)`. A plain
  `CREATE INDEX` in the migration's transaction, as 0014 and 0018 do: only an
  admin purge writes the table, one small row per purge and catalog, so the
  SHARE lock lasts a moment. 0017 and 0018 are unchanged.
- Test `the_purge_receipts_are_found_by_catalog_through_an_index` (beside the
  0017 migration test) plans the lookup by catalog with sequential scans off
  and checks the plan uses the index, and reads `pg_indexes` to pin its
  column list to `(catalog_id)` alone.
- Every other `catalog_id` foreign key with `ON DELETE CASCADE` in
  `migrations/catalog/` is already led by `catalog_id` in a primary key,
  unique key or index (including `attachment_purged_digests`, 0018), so none
  needs the same fix.
- The `undo_adoption` comment in `src/db.rs` now says 0009 to 0019; the index
  goes with its table when the test drops it.
