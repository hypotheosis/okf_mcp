# Issue #1154: example Prometheus alert rules

## Added
- `examples/prometheus/okf-mcp-alerts.yml`: a Prometheus rule file with the alerts `docs/operations.md` recommends on a metric. Each rule names the passage it comes from.
  - `OkfKeycacheReloadErrors`, `OkfHousekeepingErrors`, `OkfClockCheckErrors`: `increase(<counter>{outcome="error"}[1h]) > 0`, the form the metric reference gives, on the three counters whose `outcome` has an `error` value.
  - `OkfOauthRefreshTokenReused`: `increase(okf_oauth_refreshes_total{result="reused"}[1h]) > 0` ("Concurrent refreshes").
  - `OkfRedisErrors`: `increase(okf_redis_errors_total[1h]) > 0` ("Redis": alert on the counter rising). It also covers the `/healthz` `"redis": "unavailable"` recommendation, whose failed probe counts as operation `get`.
  - `OkfRatelimitFallbacks`: `rate(okf_ratelimit_fallbacks_total[5m]) > 0` (the metric reference: any rate above 0). It also covers `"rate_limits": "degraded"`.
- `tests/prometheus_alerts.rs`: parses the rule file and asserts that every metric an `expr` names is in `Metrics::ALL_FAMILIES` (with histogram suffixes folded as in the Grafana test), that every matcher's label is one the family carries, and that every matcher value is one the server emits (from the closed sets' `ALL` lists). Also checks each rule has a severity, a summary and a description, and that renaming a metric or a label value fails the check.
- `tests/support/promql.rs`: the PromQL name extractor and family folding, moved out of `tests/grafana_dashboard.rs` so both tests share it.
- Dev-dependency `serde_yaml_ng` 0.10.0 (the maintained fork of the archived `serde_yaml`); the tree had no YAML parser.

## Changed
- `docs/operations.md`: the metrics section links the rule file and lists what it covers.

## Not in the file
- Recommendations to alert on a log line (the clock check's `error` line) are not Prometheus metrics. `okf_clock_offset_seconds` is a gauge that could express the offset threshold, but the document recommends the log line, so no rule was added.
- "Watch" advice for `okf_cache_evictions_total{cause="size"}` rising (cache sizing) names no threshold or alert, so it is not a rule.

## Notes
- `promtool` was not installed here, so `promtool check rules` was not run.
- Label values come from `Enum::ALL`, the lists the server pre-registers its counters' series from. A family keeps no registry of its labels' values, so `emitted_values` in the test names each family and label pair; a new alert on another label adds its pair there.
