# Issue #1111: tests for X-Trace-Id on more routes

## Added

- `trace_id_header_on_mcp_oauth_console_reader_and_unmatched_routes`
  (`src/http/telemetry_tests.rs`): one table of answers, run at both span
  filters (`info` and `trace`). For each it asserts that `X-Trace-Id` equals
  the exported request span's trace id (and is not zeros), or that it is
  absent:
  - `POST /mcp` (a successful `initialize`): present and matching;
  - `POST /oauth/token` (a successful code exchange): present and matching;
  - `GET /oauth/authorize` (the consent page): present and matching;
  - `GET /ui/manifest.json` (a console route that is not an embedded
    file): present and matching;
  - `GET /read/` and `GET /read/manifest.webmanifest` (the reader's
    rendered pages, marked `StaticFile`): absent;
  - an unmatched path's 404: absent.

## Changed

- Nothing in production code. `claims.json` gains the claims from the audit of this change.

## Notes

- The console's HTML pages (`/ui/`, from `ui::asset`) are embedded static
  files and carry no header; the existing `a_response_carries_the_request_spans_trace_id_header`
  already pins that for `/ui/`. The issue's "a console page: present" holds
  only for the console's non-file routes, so the test uses
  `/ui/manifest.json` (and `/ui/brand.json` stays covered by that test).
- Mutation checks: making `read::rendered` skip `static_file` fails the test on
  `/read/`; skipping the header insertion for `/mcp` fails it on `POST /mcp`.
  Both were restored.
