# M23 Task 10: downloads, `get_attachment` and the `get_concept` listing (issue #1378)

## Added

- `get_attachment(path, catalog?, revision?, changeset?, inline?)`, a read-only tool. It returns the attachment's `sha256`, `size`, `media_type`, a short-lived `download_url` and its `expires_at`, and with `inline: true` the captured text of a text attachment of at most `inline_max`. A purged attachment, or a stale manifest whose blob row has a different incarnation, answers `AttachmentPurged`. A catalog that is not ready refuses as `attach` does.
- `GET /attachments/download/{token}`, mounted beside the upload route only when attachments are enabled. It verifies the token before touching the store, re-checks read access through the same path as the upload route (one 401 body for every access failure), answers 410 for a replaced incarnation and 404 (logged as an integrity error) for an object missing from its bucket, and streams the object under the transfer semaphore and timeout with `Content-Disposition: attachment`, `X-Content-Type-Options: nosniff`, `Content-Security-Policy: default-src 'none'; sandbox` and `Cache-Control: private, no-store`. There is no `Range` support.
- `get_concept` gains `attachments: [{path, size, media_type, purged}]` (left out when a concept has none, or attachments are off).
- `attachments::download` (shared by the tool and the route): `content_disposition`, the blob-row and captured-text reads, and `manifests_under` / `manifest_bytes`, which read the manifests from the store with a changeset's staged entries laid over them.
- `documents::attachments_under`, the store query behind them.
- Test hooks: `Buckets::install_for_test`, `Fixture::presigned_memory_bucket`, `Fixture::lose_the_bucket`, and 28 tests in `src/attachments/download_tests.rs` (the final count: 21 from the first round, plus those the review rounds added).

## Changed

- The upload route's 401 text now covers both routes: "the link is invalid, has expired, or no longer grants access". Its busy text says a transfer may have taken too long.
- The tool reference gains `get_attachment` and states the presign revocation window; the registered-tool counts in `mcp::reference` and `mcp::annotations` are 50.
- The plan's Task 10 carries a dated correction (see Notes).

## Notes

- A snapshot never holds a manifest, so the plan's "from the snapshot or overlay" could not work. Manifests are read from the `documents` rows, with the pinned changeset's entries over them. The `kind` column is not consulted (publish sets it since Task 9, but the read needs only the path range).
- In presign mode (S3 with `download = presign`) the URL is minted after the access check and then bypasses the server, so lost access stays usable through links already issued for at most `DOWNLOAD_LIFETIME` (five minutes). Proxy mode re-checks on every redemption. The revocation test is scoped to proxy mode, and the window is in the tool reference.
- `Content-Length` comes from the blob row; a stored HTML or SVG file is served inert (attachment, nosniff, sandboxing CSP).
- Task 9's publish sets `revisions.attachment_manifest`, so the revision test no longer flags the revisions by hand.

## Review round 1 (Brooke, PR #1487)

- The download's deadline no longer depends on the client reading. A spawned task owns the transfer permit and the store stream and feeds the response body through a two-chunk channel; the deadline bounds both the store read and the send, so a client that stops reading frees its slot at `transfer_timeout`. A small object that fits the channel frees its slot as soon as it is queued. The upload route reads the request body inside its handler, so its deadline already held; the presign path holds no slot.
- `documents::attachments_under` reads a byte-order range (`path COLLATE "C"` from the prefix to its computed upper bound), not `left(path, n) = prefix`, and `manifest_bytes` reads one row by exact path (`documents::live_content_at`). Catalog migration 0016 adds the partial index `documents_live_path_bytes (catalog_id, path COLLATE "C") WHERE deleted_at IS NULL`, because the primary key follows the database's collation and cannot serve a byte-order range. `%` and `_` stay literal (no `LIKE`).
- Tests: a client that stops reading loses its slot at the deadline; the folder read is a literal range and uses the new index (`EXPLAIN` with `enable_seqscan = off`).

## Review round 2 (Brooke, PR #1487)

- The download's whole preparation after the permit (store, blob-row incarnation read, bucket, object open) now runs in `open_object` under `timeout_at(deadline, ..)`; on expiry the route answers 503 and the permit drops with the handler. Before, only `get_stream` was bounded, so a stuck database read held a slot indefinitely. The upload route needed no change: everything after its permit already runs inside `timeout(transfer_timeout, ..)`.
- Test: `a_stuck_blob_read_answers_503_at_the_deadline_and_frees_the_slot` holds an `ACCESS EXCLUSIVE` lock on `attachment_blobs` from another connection (the unfixed code hangs on it).

## Review round 3 (Brooke, PR #1487)

- `get_attachment` with `inline: true` on a server with no `public_url` (a filesystem or proxy bucket) returns the text without `download_url` and `expires_at`, which are now optional in the result and absent in that case. Without `inline` the refusal tells the operator to configure `public_url`; it no longer suggests `inline`. The tool reference is regenerated.
- Test: `without_a_public_url_inline_still_returns_the_text_and_a_plain_read_names_the_fix` (revert-checked).
