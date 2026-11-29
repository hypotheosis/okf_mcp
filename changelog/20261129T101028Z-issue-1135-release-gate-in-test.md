# Issue #1135: gate.sh test runs the release suite when its files change

## Added
- `gate.sh test` runs `just test-release` first (no lock, bounded by
  `AGENTIC_TIMEOUT_RELEASE`, default 5m) when the change against the merge
  base with `origin/main`, or an untracked file, touches one of `release_paths`:
  `justfile`, `Cargo.toml` (the suite reads the package version from it), `release.toml`, `docs/operations.md`, `scripts/release*` and
  `scripts/test_release.py`. The list lives in `gate.sh` and the
  docs point to it. A failing suite fails the gate (its exit status, 124 for a
  timeout) before the long run starts. `gate.sh` prints one line saying the
  suite ran, passed, or was skipped and why.
- Fail closed: when `git merge-base HEAD origin/main` or the change listing
  fails, the suite runs.
- `tools/agentic/brief-common.md` lists `gate.sh release` and explains the
  automatic run; AGENTS.md and `tools/agentic/README.md` mention it.
- Nine tests in `tools/agentic/tests/run.sh`: a touched justfile runs the suite
  before `test`; a new untracked `scripts/release-*` file runs it; an untouched
  tree skips it; a touched `Cargo.toml` runs it; a root justfile change
  is found when `gate.sh test` runs from a subdirectory; a failing suite fails
  `test` and `test` does not run; a suite that hangs ends in exit 124 without
  starting `test`; a missing merge base runs it; `lint` never runs it.
- Both git listings run from the repository root (`git -C <top>`), so the
  pathspecs do not depend on the caller's directory.

## Changed
- `gate.sh`'s limit parsing is one function, `limit_seconds`, used for the
  gate's limit and the release suite's.

## Notes
- It sits in `test`, not `lint`, as the issue's comment asked: the suite runs
  the justfile's `test` and `lint` recipes against fake tools, so it belongs
  with the gate that runs tests, and `lint` stays the fast static gate.
- `scripts/test-pg.sh`, `scripts/test-redis.sh` and `scripts/check-js.sh` are
  not in the list: the suite replaces them with stubs, so editing the real
  files cannot break it.
