# Deleting attachments on a service without ListObjectVersions (issue #1710)

## Added

- The S3 backend falls back to `ListObjectsV2` and `DeleteObjects` without version ids when
  `ListObjectVersions` answers `NotImplemented` (Garage), and logs one warning per process.
- Tests against a fake S3 service (`src/attachments/store/s3/fallback_tests.rs`).

## Changed

- Purges, the removal of an upload's temporary copy and the sweep of `tmp/` work on Garage.
  Temporary copies left by earlier failures go with the next sweep once they are older than
  its cutoff; a `purge_attachment` that failed has to be run again, while a pending admin purge
  is resumed by housekeeping.
- `docs/operations.md` and the module comment of `s3.rs` no longer say Garage implements
  `ListObjectVersions`.

## Notes

- The fallback asks `GetBucketVersioning` first and refuses a bucket with a versioning
  status, since an unversioned delete there would keep the bytes. A failed call, including
  `NotImplemented`, is refused too: it does not show the bucket keeps no versions, and a
  failed purge can be run again while a false success cannot be noticed.
- Checked against Garage v1.1.0 with a key that has read and write on the bucket: it answers
  `ListObjectVersions` with 501 `NotImplemented` and `GetBucketVersioning` with no status.
- The start-up check (a `HeadObject`) does not show whether deletes work.
