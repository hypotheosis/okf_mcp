# M23 task 9: publish, quota re-check, sweep and quota overrides (issue #1377)

## Added

- `src/attachments/publish.rs`: the attachment checks a publish makes under
  the catalog lock, in a ready catalog only (P9). `revalidate` takes the digest
  locks (P6), re-reads every live manifest against `attachment_blobs`, and
  rewrites a manifest whose blob row is gone, or has another incarnation, as
  the `Purged` tombstone with an `attachment-purged` warning (the publish still
  succeeds). It then re-checks the quota (published bytes plus the digests this
  publish newly publishes, each counted once) and sets `published_at` on those
  digests. `check_owners` refuses, on the merged workspace, an attachment whose
  `<dir>.md` is gone, naming each orphan and its concept (P3).
- `src/attachments/sweep.rs` and `Task::PruneAttachments` (`prune_attachments`,
  hourly, per store and in the cluster job; it does nothing while
  `[attachments]` is disabled). The store job removes finalized intents'
  `tmp/{id}` copies (never the content key), unfinalized intents older than 24
  hours (the content key too, unless a blob row or a younger intent names the
  digest) and unpublished blobs older than 24 hours that no open changeset
  manifest names. Each candidate is handled in its own store transaction under
  its digest lock with its eligibility re-checked, at most 500 per kind per
  pass. The reference scan casts only entries that must be manifests (ready
  catalog, `attachment_manifest`, direct-child `.files/` path, content present).
  The cluster job calls `sweep_tmp(now - 24h)` on every bucket (P8).
- Catalog cleanup removes the objects before the rows
  (`sweep::remove_catalog_objects`, called from `cleanups::Attempt::clean_catalog`):
  batches of 1000 digests, each under its lock; then one transaction locks
  `catalog_state` `FOR UPDATE`, re-checks that no inventory row came back and
  only then drops it, looping when a finalize slipped in. A bucket failure
  leaves the row for the next run. `cleanups::run_with_buckets` takes the
  bucket registry; `cleanups::run` is `run_with_buckets(.., None, ..)` and keeps a
  catalog that still has attachments for a later run.
- Quota override: `catalogs::set_attachment_quota`,
  `PUT /api/v1/catalogs/{catalog}/attachment-quota` (`{"bytes": N}` or
  `{"bytes": null}`; admin key that reaches every catalog only) and
  `okf-mcp catalog quota NAME SIZE|--default`, audited as `catalog.quota_changed`
  (`from`, `to`). The same value again changes and records nothing.
- `changesets::manifest_paths`, `ingest::catalog_quota` (shared by ingest and
  publish) and `BucketHandle::open_named`.

## Changed

- `publish` copies `changeset_entries.attachment_manifest` onto
  `revisions.attachment_manifest` (false for a deletion), writes documents with
  `Derived::of_path(path, doc, ready)` (readiness read under the lock) and, when
  the catalog was not ready and attachments are enabled, calls
  `readiness::try_mark_ready` after its commit so moving the legacy `.files/`
  content out makes the catalog ready. A failure there is logged, never
  returned.
- `RevisionRecord` gains `attachment_manifest`.
- `docs/operations.md`: the housekeeping task list and metric label, the
  "Attachment sweep" section, the `catalog quota` command and the
  `catalog.quota_changed` audit action.

## Notes

- The sweep's futures are boxed (`Box::pin`) where they nest: the debug-build
  futures of these store transactions overflow a 2 MiB test-thread stack
  otherwise.
- Not covered here: the MinIO multipart test
  (`the_bucket_sweep_reclaims_a_crashed_multipart_upload`) needs an S3 server,
  and the race between catalog deletion and a finalize in both orders is
  covered by the cleanup's lock-and-recheck loop and the
  `finalize_refuses_when_catalog_cleanup_removed_its_intent` test rather than a
  two-sided deterministic interleaving.
