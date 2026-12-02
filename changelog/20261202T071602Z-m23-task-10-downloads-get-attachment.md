# M23 Task 10: downloads, `get_attachment` and the `get_concept` listing (issue #1378)

## Added

- `get_attachment(path, catalog?, revision?, changeset?, inline?)`, a read-only tool. It returns the attachment's `sha256`, `size`, `media_type`, a short-lived `download_url` and its `expires_at`, and with `inline: true` the captured text of a text attachment of at most `inline_max`. A purged attachment, or a stale manifest whose blob row has a different incarnation, answers `AttachmentPurged`. A catalog that is not ready refuses as `attach` does.
- `GET /attachments/download/{token}`, mounted beside the upload route only when attachments are enabled. It verifies the token before touching the store, re-checks read access through the same path as the upload route (one 401 body for every access failure), answers 410 for a replaced incarnation and 404 (logged as an integrity error) for an object missing from its bucket, and streams the object under the transfer semaphore and timeout with `Content-Disposition: attachment`, `X-Content-Type-Options: nosniff`, `Content-Security-Policy: default-src 'none'; sandbox` and `Cache-Control: private, no-store`. There is no `Range` support.
- `get_concept` gains `attachments: [{path, size, media_type, purged}]` (left out when a concept has none, or attachments are off).
- `attachments::download` (shared by the tool and the route): `content_disposition`, the blob-row and captured-text reads, and `manifests_under` / `manifest_bytes`, which read the manifests from the store with a changeset's staged entries laid over them.
- `documents::attachments_under`, the store query behind them.
- Test hooks: `Buckets::install_for_test`, `Fixture::presigned_memory_bucket`, `Fixture::lose_the_bucket`, and 21 tests in `src/attachments/download_tests.rs`.

## Changed

- The upload route's 401 text now covers both routes: "the link is invalid, has expired, or no longer grants access". Its busy text says a transfer may have taken too long.
- The tool reference gains `get_attachment` and states the presign revocation window; the registered-tool counts in `mcp::reference` and `mcp::annotations` are 50.
- The plan's Task 10 carries a dated correction (see Notes).

## Notes

- A snapshot never holds a manifest, so the plan's "from the snapshot or overlay" could not work. Manifests are read from the `documents` rows, with the pinned changeset's entries over them. The `kind` column is not consulted, because publish does not set it yet (Task 9).
- In presign mode (S3 with `download = presign`) the URL is minted after the access check and then bypasses the server, so lost access stays usable through links already issued for at most `DOWNLOAD_LIFETIME` (five minutes). Proxy mode re-checks on every redemption. The revocation test is scoped to proxy mode, and the window is in the tool reference.
- `Content-Length` comes from the blob row; a stored HTML or SVG file is served inert (attachment, nosniff, sandboxing CSP).
- Until Task 9's publish sets `revisions.attachment_manifest`, the revision test flags the revisions by hand.
