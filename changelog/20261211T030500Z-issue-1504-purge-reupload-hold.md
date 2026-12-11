# Purged bytes cannot be uploaded again while an older presigned URL lives (#1504)

A presigned download URL names the blob's content-addressed key and is redeemed
by the bucket, so a URL issued before a purge could fetch the same bytes if
they were uploaded again before it expired.

- Catalog migration `0018_attachment_purged_digests.sql` adds
  `attachment_purged_digests (catalog_id, sha256, purged_at)`.
- A purge records its digest there (`attachments::purge_hold::record`), for
  every purge, in the purge transaction under the digest lock. The time is a
  fresh clock reading taken after the slow work, right before the commit: until
  the commit the blob row is visible to `get_attachment`, which can still mint
  a URL, so the hold must run from the commit, not from the purge's start
  (review of the PR). The record is one upsert right before the commit;
  the housekeeping prune runs in a bounded `store_tx`, so a locked row fails
  the step instead of hanging it.
- Ingest refuses a digest purged within `PURGE_REUPLOAD_HOLD`
  (`DOWNLOAD_LIFETIME` plus a 60 second skew margin): early in `prepare`, and
  authoritatively in `finalize` under the digest lock. The error is
  `OkfError::Refused`: "this content was purged recently; try again after
  <time>". All bucket modes, no waiting inside the upload.
- Every download link is issued as of a clock reading `get_attachment` takes
  before it reads the blob row, and expires `DOWNLOAD_LIFETIME` after it,
  however long the bucket lookup and signing take: the store's `presign_get`
  takes that `signed_at` (S3 signs with it as the presigning start time), and a
  link that would already have expired is refused ("the download link expired
  before it could be issued; try again"). A download that found the blob row
  read the clock before the purge committed, so its URL expires inside the
  hold even if it is signed after the commit (review of the PR, round 3).
- Rows are kept only for the hold: an upload (`finalize`) deletes the expired rows of the digests it locks and
  the `prune_attachments` sweep deletes the rest (`StoreSweep::purge_holds`).
- `docs/operations.md`: the re-upload case of the presign limit is closed; the
  bucket's own error after a purge remains documented.

Not done here: an incarnation in the object key (`ObjectKey::blob`), which
would also close the bucket-error case; a separate follow-up.
