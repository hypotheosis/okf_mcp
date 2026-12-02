# M23 Task 3: attachment migrations and classification

Issue #1371, part of epic #1368 (concept attachments). Plan:
`docs/superpowers/plans/2026-12-01-okf-mcp-attachments.md`, Task 3.

## Added

- Account migrations 0054 to 0057, one existing table's exclusive lock per
  file (as 0037 and 0038): 0054 the `buckets` registry and `stores.bucket`
  (its foreign key NOT VALID); 0055 `catalogs.bucket` (default `default`) and
  `catalogs.attachment_quota` (its CHECK NOT VALID); 0056 the audit
  `target_kind` `bucket` (NOT VALID); 0057 validates all four constraints
  (the pattern of 0038 and 0039).
- Catalog migrations 0009 to 0015, one existing table's exclusive lock per file (as 0038 and 0055): `attachment_blobs`, `attachment_text`
  (with a generated, indexed `tsvector`) and `attachment_uploads`;
  `catalog_state.attachments_ready_at` (NULL for every existing catalog);
  `attachment_manifest` on `changeset_entries` and `revisions`; the document
  kind `attachment` in `documents_kind_check` (NOT VALID in 0012, validated in
  0015); indexes on `attachment_uploads (catalog_id)` and, partial,
  `(changeset_id) WHERE changeset_id IS NOT NULL`, so the cascade and SET NULL
  do not scan the table. Later catalog migrations start at 0016.
- `DocKind::Attachment`, `DocKind::attachment(path, ready)` and
  `Derived::of_path(path, doc, ready)`: a path is an attachment only when the
  catalog is ready and `AttachmentPath::parse` accepts it.
- Audit actions `bucket.added`, `bucket.changed`, `bucket.removed`,
  `store.bucket_changed`, `catalog.quota_changed`, `attachment.admin_purged`
  and `catalog.attachment_purged`, and `Target::Bucket`.
- Tests: both migrations' schema, existing catalogs not ready and with the
  `default` bucket, classification by readiness, the bucket audit target, and
  every analysis skipping an attachment document.

## Changed

- `SnapshotDoc::in_link_graph` is false for an attachment, so links, backlinks
  and index drift skip it.
- `catalog.attachment_purged` is a catalog event (recorded on the catalog's
  store), so the catalog events are seven, not six.
- The plan's Task 3 carries a dated correction (issue #1371).

## Notes

- No catalog is ready yet (Task 7 adds the transition), so classification, and
  every existing call to `Derived::of`, behave as before with attachments
  absent or disabled. Tasks 7, 9 and 13 must switch their callers to
  `Derived::of_path` with the readiness they read under their lock.
- `docs/operations.md` still says "six catalog events"; Task 17 updates it.
- A `Snapshot` lists markdown files only, so it never holds an attachment
  document today; the analyses are checked with a test-only re-labelling.
