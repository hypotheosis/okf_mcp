# Issue 1263: `gate.sh dylint` could report green without linting okf_mcp

## Cause

Cargo decides a crate is fresh by comparing its source files' mtimes with the
cached fingerprint, and neither the lint level nor the lint run is part of that
fingerprint. Reproduced on a worktree: after one green `gate.sh dylint`, a file
that gained a private `fn` with no `#[tracing::instrument]` but carried an
mtime older than the cached fingerprint (`touch -d 2020-01-01`) made
`gate.sh dylint` exit 0 with no `Checking okf_mcp` line. The same file with a
current mtime failed as it should. A failing run is never cached (cargo writes
no fingerprint for a failed unit), so only a stale-mtime tree on top of an
earlier green run hides a violation.

The lint (`uninstrumented_fn` in hyp-rust-policy-lints) is not at fault: it
checks each function body for the `tracing_attributes` expansion and does not
look at callers. No change is needed there.

## Change

- `tools/agentic/dylint.sh` (run by `just dylint`, so by `gate.sh dylint` too)
  touches `src/lib.rs`, `src/main.rs` and `src/bin/okf-maintenance.rs` before
  `cargo dylint`, so the lib and both binaries are always rebuilt and linted.
- It fails with exit 1 when `cargo dylint` exits 0 but printed no
  `Checking okf_mcp` / `Compiling okf_mcp` line. It sets `CARGO_TERM_COLOR`,
  `CARGO_TERM_QUIET` and `CARGO_TERM_VERBOSE` so the caller's environment cannot
  hide that line.
- Tests in `tools/agentic/tests/run.sh` (stub cargo): the cargo arguments and
  deny flag, a checked run, an unchecked green run, a `Compiling` line, a
  prefix-named crate, failure statuses kept, the roots touched and nothing else,
  running from a subdirectory, the environment overrides, no temp file left,
  and the justfile calling the script.
- `docs/contributing/policy-lints.md`, `tools/agentic/README.md` and
  `tools/agentic/brief-common.md` no longer tell anyone to touch the roots by
  hand.

The touch bumps three mtimes, so the next `just lint` or `just test` in the
same worktree rebuilds `okf_mcp`.
