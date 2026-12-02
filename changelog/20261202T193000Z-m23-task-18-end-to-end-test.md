# M23 Task 18: end-to-end test and milestone changelog (issue #1386)

## Added
- `tests/attachments.rs` (a module of `tests/it.rs`): one test, `attachments_work_end_to_end_across_two_buckets_and_survive_a_lost_one`, over a real server, two catalog stores and the shared test MinIO (`scripts/test-s3.sh`; with no `TEST_S3_*` variables the test says so and returns, as the S3 backend's tests do). It runs in both `OKF_TEST_STORE` modes.
  - Setup: two versioned buckets named for the run (`default` from the configuration, `acme` through `POST /api/v1/buckets`), the store `store-a` pinned to `acme` and to team `alice`, team `bob` on `main`, an admin operator, and a catalog plus an empty import target for each team. The owners' keys name their own catalogs.
  - For each team: `attach` with a real `PUT` of a 300 KiB incompressible file, `attach_inline`, publish, a `search` with `attachments: true`, `get_attachment` in presign mode (the link names the bucket's own endpoint) and in proxy mode, download and byte comparison, `move_concept`, `revert` of the move, an export, an import into the empty catalog (the bytes are fetched back from the copy), and the owner purge of the inline file.
  - Placement: every object of team A's catalogs is in `acme` and none in `default`, and the reverse for team B.
  - Operator purge by digest of the file both teams attached: all four catalogs are tombstoned, four mails reach the owners (two each), a proxy link issued before the purge answers 410, and no object version or delete marker with that digest remains in either bucket.
  - Outage: team A's bucket endpoint is a forwarding proxy that the test stops; after a restart, the download of team A's file answers 503 `AttachmentsUnavailable`, `attach_inline` is refused with the same kind, team A's concept reads and publish still work, and team B's attachments still work.
- `changelog/20261202T192236Z-m23-milestone-attachments.md`, the milestone changelog.

## Changed
- The plan's Task 18 carries a dated correction (see Notes).

## Notes
- MinIO is never stopped, restarted or reconfigured. The outage is a `StoreProxy` (the M21 test's way of taking a database away) in front of one bucket's endpoint.
- Proxy mode for `default` needs a restart with `download = "proxy"`, because the configuration owns that bucket; team A's bucket is switched with `PUT /api/v1/buckets/acme`. The test polls for the new link form, since the change reaches the server through the change feed.
- A presigned URL issued before a purge is not asserted to fail (issue #1504, `docs/operations.md` "Known limits"); the proxy 410 and the empty version listing are.
- Findings that are not bugs: a key granted every catalog reaches other teams' catalogs (the test keys name their catalogs); `get_attachment` with `inline: true` reads the text captured at upload, not the bucket, so it keeps answering while the bucket is down; `docs` is repository machinery, not a folder for concepts.
- The test's future is large, so the scenario is boxed (`Box::pin`) as the library's own large-future tests do.
- The buckets this test creates are removed at the end of a passing run; a failing run leaves them on the test server, which lives for one run.
