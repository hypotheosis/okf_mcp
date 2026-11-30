# Issue #1153: every closed-set counter has its series at 0 from the first scrape

## Added
- `closed_set!` (in `telemetry::metrics`): gives a fieldless enum an `ALL`
  constant from one variant list that also feeds an exhaustive `match`, so a
  variant missing from the list fails to compile.
- `Invalidation::KINDS`, with a test that builds one of each variant.
- `Metrics::new` adds 0 to every combination of label values of the 18
  counters whose labels are all closed sets (167 new series, plus the 4 of
  `okf_oauth_refreshes_total` from #887), through one helper, `preregister`.
- Tests: every such series is present at 0 before any record
  (`every_closed_set_counter_series_exists_at_zero_before_any_record`), and
  every `_total` family has a series before any record
  (`every_counter_has_its_series_before_any_record`), so a new counter must be
  pre-registered or named as open-labelled.

## Changed
- `RefreshResult`, `MailStatus` and `Task` take their `ALL` from `closed_set!`.
- `docs/operations.md` says which series exist from the first scrape.

## Notes
- All 18 counters have closed labels; none was skipped. The up-down counters
  (`http.server.active_requests`, `okf.mcp.sessions.active`) are not event
  counters and stay as they were.
- `okf_mail_jobs_total` has 3 permanent zero series per replica (the providers
  it is not configured with).
