# Issue 1278: the README /healthz row names rate_limits

The Routes table row for `GET /healthz` listed the body as `database`,
`cached_catalogs`, `clock` and `redis`. The handler also returns
`rate_limits`.

## Changed

- README.md: the body example gains `"rate_limits": ...`, and a clause after
  the `redis` clause says `rate_limits` is `"shared"`, `"degraded"` (the last
  shared rate-limit call failed, so each replica counts its own buckets) or
  `null` without `[redis]`, and never changes the status.

## Checked against

- src/http/mod.rs (`Health.rate_limits` doc and `healthz`): values, `null`
  without `[redis]`, status unaffected.
- docs/operations.md section 7, "Health and time": the same values and
  meaning; no disagreement found.
- The rest of the row (`cached_catalogs`, `clock`, `redis`, 200/503, 2 s)
  matches the handler.

Docs only: no code or test changes.
