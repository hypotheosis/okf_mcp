# Issue #1287: pin X-Trace-Id on /read/shell.json

Date: see the file name (UTC).

## What changed

`trace_id_header_on_mcp_oauth_console_reader_and_unmatched_routes`
(`src/http/telemetry_tests.rs`) gained a row for `GET /read/shell.json`,
expecting `X-Trace-Id` equal to the trace id of the exported
`GET /read/shell.json` request span. The route needs no credential, and the
test's existing status check asserts a 200; a new check parses the body as
JSON and requires its `files` array, so the row cannot pass on a fallback page.

## Why

`shell` returns `Json`, not an embedded file, so `request_telemetry` should
add the header. Nothing pinned that: marking it `StaticFile` along with the
reader's rendered pages would have failed no test.

## Check that the row bites

Changing `shell` to return `static_file(Json(..).into_response())` made the
test fail with "info /read/shell.json: no trace id header". The change was
reverted and the file touched. No production code changed.

## Other routes

The two telemetry tests pin the header on `/api/v1/.../health`, `/healthz`,
`/ui/brand.json`, `/ui/manifest.json`, `POST /mcp`, `POST /oauth/token` and
`GET /oauth/authorize`. Not pinned by either, found by listing the
`.route(` calls: the `/.well-known/oauth-protected-resource` and
`/.well-known/oauth-authorization-server` documents, `POST /oauth/revoke`,
the client registration route in `src/oauth/clients.rs`, and the rest of
`/api/v1`. They are left for follow-up issues.
