# Issue 1176: The Grafana example dashboard chooses its data source with a variable

## Added
- `examples/grafana/okf-mcp.json`: a `datasource` template variable (type `datasource`, query
  `prometheus`, first in the list). Every panel, target and the `job` and `tool` variables use
  `{"type": "prometheus", "uid": "${datasource}"}`.
- `tests/grafana_dashboard.rs`: every `datasource` anywhere in the dashboard is `${datasource}`; the
  variable exists first with `query: "prometheus"`; there is no `__inputs` and no `${DS_`.
- `docs/operations.md`: an upgrade note to re-import a dashboard from before v0.33.0.

## Changed
- `__inputs` and `DS_PROMETHEUS` are gone, so a UI import asks no data-source question and a
  provisioned or API-posted copy renders without editing. The data source can be switched from the
  dashboard header (Prometheus, Thanos Query, Mimir, VictoriaMetrics).
- `docs/operations.md` names the `job` and `tool` variables (`catalog` was removed in #1159).

## Notes
- The three new tests were shown to be real by hard-coding one panel's uid: the datasource test
  went red; the change was reverted.
- No Grafana runs in the gates; the import and provisioning behaviour is ensured structurally by
  the tests, not by a manual import.
