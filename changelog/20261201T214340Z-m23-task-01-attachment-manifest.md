# M23 Task 1: attachment manifest, path rules, errors and config

Issue #1369, part of epic #1368 (concept attachments).

## Added

- `src/attachments/`: `manifest` (`AttachmentName`, `Digest`, `AttachmentPath`,
  `Manifest`) and the types of `buckets` (`BucketName`, `BucketBackend`,
  `DownloadMode`, `BucketRow`). The registry that uses them is a later task.
- `AttachmentName::new` NFC-normalizes and refuses empty or over-long names,
  control characters, `/` and `\`, `.` and `..`, a trailing `.md` (so an
  attachment is never a concept) and a trailing `.purged.json` (reserved for
  exported tombstones).
- `AttachmentPath::new` and `parse` map `<concept stem>.files/<name>` to its
  owning concept and back; `parse` answers `Some` only for such paths.
- `Manifest::{Live, Purged}` serialize as compact JSON with sorted keys, reject
  unknown fields, and read `purged` only when it is `true`.
- `OkfError::{AttachmentTooLarge, AttachmentQuotaExceeded, AttachmentPurged,
  AttachmentsUnavailable}`, answered with 413, 413, 410 and 503. The bucket name
  of the last stays out of the response and goes to the local log.
- `[attachments]` configuration (`AttachmentsConfig`) with its defaults and
  validation, including `[attachments.default_bucket]`.
- Dependencies: `uuid` (`v4`, `serde`), sqlx's `uuid` feature, `unicode-normalization`,
  and `url`'s `serde` feature.

## Changed

- `StoreName::parse` now shares its name rule with `BucketName` through
  `stores::is_name_slug`; the accepted names are unchanged.
- The attachments plan names the changelog form `m23-task-NN-<slug>` and
  records how this task's types and config differ from its sketches.

## Notes

- With `[attachments]` absent or `enabled = false` nothing else changes: no tool,
  route or migration is added, and the table validates with its defaults.
- Operator docs for the new errors, and `docs/reference/tools.md`, come with the
  routes and tools that return them (Tasks 8 and 10).
