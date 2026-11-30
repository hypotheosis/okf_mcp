# Policy lints (dylint)

One project policy is enforced by a [dylint](https://github.com/trailofbits/dylint) lint
library from [hyp-rust-policy-lints](https://github.com/hypotheosis/hyp-rust-policy-lints),
pinned by tag in `[workspace.metadata.dylint]` in the root `Cargo.toml`. Only its
`hyp_tracing` library is loaded (`pattern = "lints/hyp_tracing"`); the `hyp_hegel` library
(property-test policy) is not.

| Library | Lint | Fires on |
|---|---|---|
| `hyp_tracing` | `uninstrumented_fn` | A non-test function without `#[tracing::instrument]` |
| `hyp_tracing` | `instrument_exemption_without_justification` | An `allow` or `expect` of the above with no `reason` |

`const fn`, closures and code compiled only for tests are out of scope for
`uninstrumented_fn`.

**Level.** The lint is at deny (`just dylint` passes `-D uninstrumented_fn`). A new
function needs `#[tracing::instrument]` or a reason-bearing exemption, and
`tools/agentic/gate.sh dylint` is a required gate before every push. The library sets `#![recursion_limit = "256"]` because the nightly
`dylint` builds with overflows the default query depth on `app::load`'s future.

## Running

```bash
cargo install --locked cargo-dylint dylint-link   # once
tools/agentic/gate.sh dylint                      # shared lock, 45 m limit
cargo dylint list --all                           # must list uninstrumented_fn
```

The first run builds the lint library on its own pinned nightly, which takes a few minutes.
`just dylint` passes `--all-targets` so test targets are compiled and excluded properly. If
`cargo dylint list --all` does not list the lint, nothing was checked.

`[workspace.metadata.dylint]` is the only table dylint reads (`[package.metadata.dylint]` is
ignored: "No libraries were found"). That is why `Cargo.toml` has an otherwise empty
`[workspace]` table. Its `exclude = [".worktrees"]` keeps git worktrees nested in the
checkout, whose branches may predate the table, from failing with "current package believes
it's in a workspace when it's not".

The lint level (`-W` to `-D`) is not part of Cargo's fingerprint, and
Cargo decides a crate is fresh by comparing source mtimes with the cached fingerprint. A run
could therefore replay old diagnostics, or report green without linting `okf_mcp` at all when a
changed file's mtime is older than the fingerprint (a restored or copied tree, a seeded target;
reproduced in #1263). `just dylint` runs `tools/agentic/dylint.sh`, which touches
`src/lib.rs`, `src/main.rs` and `src/bin/okf-maintenance.rs` first, so the crates are always
rebuilt and every module linted, and which exits 1 when `cargo dylint` exits 0 without printing a
`Checking okf_mcp` (or `Compiling okf_mcp`) line. Nothing needs to be touched by hand any more.
The touch bumps those files' mtimes, so the next `just lint` or `just test` rebuilds `okf_mcp`.

## Instrumenting a function

```rust
#[tracing::instrument(level = "trace", skip_all, fields(user_id = user.id()))]
fn load_profile(user: &User, name: &str) -> Result<Profile, OkfError> { ... }
```

- **Level.** Public entry points into a module use `debug`; private helpers use `trace`.
  The HTTP request span, `mcp <tool>`, publish and the background roots use `info`; HTTP
  handlers and other public or async functions use `debug`, beneath those roots (corrected,
  issue #497, 2026-11-16: handlers were listed as `info`, but the sweeps made them `debug`).
  With the OTLP span
  filter at `info`, the helper spans are disabled callsites (one atomic load each) and cost
  nothing. Raising `traces_filter` to `debug` or `trace` gives the full call tree.
- **`skip_all`, always.** `#[instrument]` records every argument with `Debug` unless told
  otherwise, and a request's arguments carry credentials, document text and caller input.
  Record values only through `fields(...)`.
- **Safe field values.** Catalog names that exist, counts, generations, `user_id`, `key_id`,
  enum discriminants (`as_str`, `kind()`), and sizes recorded as `i64`. Never a name, an
  email address, a path, a query, document or concept text, SQL, a URI, a header, a token or
  an error message.
- **Validate before recording.** A span field or metric label taken from a path segment,
  query or body is recorded only after it has been validated against server state: a loaded
  catalog, an existing user id. Declare the field `tracing::field::Empty` and record it once
  the check has passed. A refused or unknown value never reaches a span or a metric series.
- **Integer fields are `i64`.** Other integer types export as strings.
- **Never `err` or `ret`.** `err` logs every `Err` at ERROR, which is wrong for validation
  failures, and records the error's text. `ret` records the return value.
- **MCP tools (`rmcp` macros).** The functions that `#[tool_router]`, `#[tool]` and
  `#[tool_handler]` generate are not flagged and need no exemption. The `info` span of a
  tool call comes from `OkfServer::call_tool` (written by M15 Task 3); each tool method takes
  `#[tracing::instrument(level = "debug", skip_all, ...)]` below `#[tool]`. The
  `RequestContext` argument carries the request's headers, the bearer credential among them,
  so `skip_all` is not optional.
- **`async fn`.** `#[tracing::instrument]` instruments the returned future, so no manual
  `.instrument(...)` is needed.

## Events

`skip_all` protects arguments only. An event (`info!`, `warn!`, `error!`, ...) has three
kinds of content that must not be exported:

- **Caller text:** a client id, a redirect URI, an email, a name, a path, a query value, a
  header.
- **Error text:** `%error` of an `OkfError`, `sqlx::Error`, `reqwest::Error` or a provider
  error. Its message can name a path or echo input.
- **Content:** a document, a mail body, a link.

Send all three to the target `okf_mcp::local_only` (the `LOCAL_ONLY` constant in
`src/telemetry/subscriber.rs`), which both OTLP layers turn off, so they reach stderr only.
The exported event beside it keeps a closed value (`kind`, a count, a status):

```rust
tracing::error!(kind = error.kind(), "request failed");
tracing::error!(target: LOCAL_ONLY, error = %error, "request failed (detail)");
```

`split_event!` writes both events in one call and is the usual way:

```rust
split_event!(
    warn,
    { reason = error.code(), },
    { client_id, error = %error, },
    "refused an OAuth client"
);
```

The message must be a plain literal (no `{captured}` arguments); write the two events out
when it needs one. Who did it counts as caller text: a user name, an `actor`, and a
`key_id` (a console session's key id is `session:<name>`) go in the `LOCAL_ONLY` half. A
user id, a job id, a catalog name that exists and an enum's `as_str` stay in the exported
half. Events under a target outside `okf_mcp` are never exported and need no split.

A reviewer checks every new event against this list.

## Exempting

Wrap the `allow` in `cfg_attr(dylint_lib = "hyp_tracing", ...)` so ordinary builds do not
warn about an unknown lint (`[lints.rust.unexpected_cfgs]` in `Cargo.toml` declares the cfg),
and always give a `reason`. It can sit on a function, an `impl` block or a module.

```rust
#[cfg_attr(
    dylint_lib = "hyp_tracing",
    allow(uninstrumented_fn, reason = "trivial field accessor: returns a field")
)]
```

The lint only checks that a reason exists. Reviewers check that it is true. These are the
accepted reasons. Anything else needs a review discussion.

- **Trivial accessors and conversions.** The span would cost more than the body and record
  nothing new. Group them in one `impl` block and exempt the block.
- **`Display` and `Debug` impls, and the helpers only they call.** They run inside the
  subscriber while it formats an event, and opening a span there re-enters it.
- **Per-byte or per-element predicates in a hot loop** (the `okf` parser).
- **One-line adapters** that only delegate to an instrumented function.
- **Code that runs before the subscriber exists:** `main`, `Telemetry::start` and the
  subscriber builder (the last two arrive with M15 Task 1). A span there is recorded nowhere.
- **Exporter, processor and subscriber trait impls in `src/telemetry/`.** A span there feeds
  back into the exporter.
- **Constant trait plumbing,** such as `JsonSchema` impls that return fixed schemas.
- **Span makers and code that captures the enclosing span:** `request_span`, the
  `on_response` hook and `capture_request_span` (the span-making code of M15 Task 3). Their own span would become the request's
  parent, or be captured in place of it.
