# Issue 1427: CLM-1815 retired, its replacement recorded

Date: see the file name (UTC).

CLM-1815 said `/healthz` gets `X-Trace-Id` like any route and that "probes
usually have no exported trace", so the header is then omitted. The first
half and the omission both hold, and both are already pinned by tests from
#1105 (commit 78467fe2): `a_response_carries_the_request_spans_trace_id_header`
shows `/healthz` carries the span's trace id under an exporter, and
`a_response_has_no_trace_id_header_without_a_trace` shows it carries none
without one. "Usually" is an operational generalization about probes that
the repository cannot show, so the claim is retired and replaced by the
condition the code and tests do show.

- `src/http/mod.rs`: doc comment on `request_trace_id` states the condition
  (a valid trace id on the request span), the same for `/healthz`. No
  behaviour change.
- `claims.json`: CLM-1815 retired; a replacement (derived from CLM-1807)
  records the present-with-trace and absent-without-trace behaviour.
- Mutation check (`gate-check.sh mutate`, record
  `target/gate-records/6c471c85172d.jsonl`): with `request_telemetry`
  inserting an all-zeros header when there is no trace, the absence test
  fails (`failed_as_expected`).
