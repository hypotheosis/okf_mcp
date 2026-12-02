# Issue #1510: fair sweep batches, cancellable bounded export reads

Two findings from the review of the milestone PR #1509.

## Changed
- **Sweep fairness** (`src/attachments/sweep.rs`). The three selectors (finalized intents, stale intents, unpublished blobs) used to take the oldest 500 candidates and stop, so 500 old candidates in an unavailable bucket were selected, and failed, on every pass, and a healthy bucket's newer candidates were never attempted. Each selector now pages by keyset (`created_at` and the row key) and, once a candidate of a catalog fails, excludes that catalog for the rest of the pass (`catalog_id <> ALL(...)`), until 500 candidates were removed or failed or none are left. No schema change: the skip lasts one pass, and the next run tries the catalog again. A candidate with nothing to do (no registry row) does not count against the batch.
- **Export reads** (`src/store/export.rs`). `ExportOptions` gains `blob_timeout`, set from `[attachments].transfer_timeout` by the HTTP route and the command line. Each attachment's open and read is bounded by it and watches a `CancellationToken` that fires when the export future is dropped (the route's timeout, a client that left). The bound is applied to the bucket's stream before `SyncIoBridge`, so a stalled bucket fails the blocking writer's read, which releases the stream and the spool file, instead of parking the worker.

## Tests
- `a_failing_bucket_with_a_full_batch_of_older_candidates_does_not_starve_a_healthy_one` (a full batch of older failing candidates of each kind, one healthy candidate of each kind; fails on the old code).
- `dropping_an_export_stalled_on_a_bucket_releases_the_stream_and_the_spool` and `an_export_stalled_on_a_bucket_fails_at_the_blob_timeout` (a bucket stream paused mid-body; both fail without the cancellation and the bound).

## Notes
- The skip is per catalog, not per bucket: catalogs sharing a dead bucket each cost one failed attempt per kind per pass.
- The bound is per attachment (open plus read), as a proxied download's is per transfer; an export of many attachments can still last longer than `transfer_timeout`, but the route's own timeout drops it and now cancels the read.
