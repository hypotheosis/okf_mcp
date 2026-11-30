#!/usr/bin/env bash
# The policy lints (docs/contributing/policy-lints.md): `just dylint` runs this.
#
# It exists because cargo can report a green dylint run without linting okf_mcp
# (#1263): cargo decides a crate is fresh by comparing its source files' mtimes
# with the fingerprint's, and neither the lint level nor the lint library is part
# of the fingerprint. A source file whose mtime is older than the cached
# fingerprint (a restored or copied tree, a reflink-seeded target) is "fresh", so
# a changed file with a missing `#[tracing::instrument]` is never linted and the
# run exits 0 with no `Checking okf_mcp` line. Two guards:
#
#   1. The crate roots (the lib and both binaries) are touched first, so cargo
#      always rebuilds those crates and the lint always runs over every module.
#   2. A run that exits 0 must have printed a `Checking okf_mcp` (or `Compiling
#      okf_mcp`, when the build script runs too) line; if not, nothing was linted
#      and the run fails with exit 1.
#
# Environment: AGENTIC_DYLINT_CARGO (default `cargo`) names the cargo to run; the
# tests use a stub.
set -uo pipefail

cd "$(git rev-parse --show-toplevel)" || exit 2

for crate_root in src/lib.rs src/main.rs src/bin/okf-maintenance.rs; do
    [ ! -e "$crate_root" ] || touch -- "$crate_root"
done

# The crate line is matched on plain text, so nothing the caller's environment sets
# may colour it, silence it or turn it into a `Running` line.
export CARGO_TERM_COLOR=never CARGO_TERM_QUIET=false CARGO_TERM_VERBOSE=false

log=$(mktemp "${TMPDIR:-/tmp}/dylint-run.XXXXXX")
trap 'rm -f "$log"' EXIT

DYLINT_RUSTFLAGS="-D uninstrumented_fn" "${AGENTIC_DYLINT_CARGO:-cargo}" dylint --all -- --all-targets 2>&1 \
    | tee "$log"
status=${PIPESTATUS[0]}

if [ "$status" = 0 ] && ! grep -Eq '^ *(Checking|Compiling) okf_mcp v' "$log"; then
    echo "dylint.sh: cargo dylint exited 0 but never checked okf_mcp, so nothing was linted (#1263)." >&2
    echo "dylint.sh: check that the package is still named okf_mcp, that 'cargo dylint list --all' lists uninstrumented_fn, and that no build-script or environment change hides cargo's 'Checking' lines." >&2
    exit 1
fi
exit "$status"
