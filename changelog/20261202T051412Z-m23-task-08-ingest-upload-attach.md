# M23 task 8: ingest, the upload route, `attach` and `attach_inline` (issue #1376)

## Added

- `src/attachments/ingest.rs`: bytes in, one transaction. `prepare` streams a
  `Source` (`Stream`, `Bytes` or `File`) to `tmp/{id}` under a per-file intent
  row, sniffs the media type with `infer` plus a UTF-8 check (the client's
  claim is never an input), scans small text for secrets, checks the catalog's
  quota and records the digest. `finalize` runs on the caller's store
  transaction: `catalog_state` `FOR KEY SHARE`, the digest locks, every intent
  `FOR UPDATE` (a missing one refuses before any object is written), promote,
  blob upsert, text, finalized intent. `stage` ties them to `write::apply_staged`
  so the manifest, the blob row, the text and the finalized intent commit
  together (P4); `cleanup_tmp` removes every version of the temporary copy after
  the commit. `stage_with_fault` is the fault hook the crash tests use.
- `lock_digest`, `lock_digests` and `ATTACHMENT_LOCK_NAMESPACE` (P6) in
  `src/attachments/mod.rs`: lock keys are sorted and deduplicated before they
  are taken, so two multi-file callers cannot deadlock.
- `PUT /attachments/upload/{token}` (`src/http/attachments.rs`). The token is
  the only credential and is checked, with the user's current write access and
  the changeset's state, before the first byte of the body is read. The body is
  capped while it streams, under `max_concurrent_transfers` and
  `transfer_timeout`. Mounted only when attachments are enabled.
- The `attach` (returns a short-lived upload link and a `curl` command) and
  `attach_inline` (text or base64 up to `inline_max`) tools, registered only when
  attachments are enabled and classed as staged destructive tools.
- `App::attachment_key()` and `App::transfers()` (the signing key and the
  transfer-cap semaphore).
- Tests: `src/attachments/ingest_tests.rs`, `src/http/attachments_tests.rs`
  (including a stalled-body test that proves `transfer_timeout` answers 503,
  frees the transfer permit and stages nothing, and a read-only-member test
  that proves the write-level re-check), the
  route's entry in the open-routes guard, and S3 helpers shared from
  `src/attachments/store/s3.rs`.
- Dependencies: `infer` (media type sniffing); `tokio-util` gains the `io`
  feature (`ReaderStream`).

## Changed

- `docs/reference/tools.md`, the tool classification and the opening-words
  tests list the two new tools.
- The plan (`docs/superpowers/plans/2026-12-01-okf-mcp-attachments.md`) now
  records the shipped signatures of `prepare`, `finalize`, `cleanup_tmp` and
  `stage` (Tasks 8 and 13) and the upload route's design, each as a dated
  `Corrected (issue #1376)` note.

## Notes

- A PEM block sniffs as `application/x-x509-ca-cert`, so a rule that scanned
  only `text/*` files would have skipped a private key. Text is therefore
  scanned whenever the whole body is kept and is UTF-8 without NUL; it is
  captured for search only when the sniffed type is `text/*`. Both secret tests
  failed before this was fixed.
- The upload route answers every access failure (bad token, deleted user, lost
  write access, unlock needed, suspension) with one 401 body, so a caller learns
  nothing about which check failed. A closed changeset stays a 409.
- A failure after `prepare` leaves the intent row and `tmp/{id}` for Task 9's
  sweep; `prepare` cleans up after its own failures.
- The S3-backed ingest test runs on a 32 MiB-stack runtime: in a debug build the
  AWS SDK's futures under the ingest pipeline overflow the default 2 MiB test
  stack.
