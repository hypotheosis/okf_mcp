# Shared brief for implementation agents

The coordinator gives each agent a short task brief (the issue, its worktree and branch, the plan task, and what runs in parallel) and points it at this file. Everything here applies in full.

## Project rules
- **The plan is authoritative.** The milestone's plan under `docs/superpowers/plans/` governs, with the spec it names. Read its shared sections first (from the top through "Task dependencies"), then only your own task: `grep -n '^### Task' <plan>` finds it.
- **The plan's code has not been compiled.** Where it disagrees with `main` or with earlier merged tasks, `main` wins. Fix the plan in the same PR, inline or with a dated `> **Corrected (issue #N).**` note, then grep later tasks for the changed symbol and fix them too.
- **Read every comment on your issue before starting.** Earlier tasks leave heads-ups there.
- **Read `tools/agentic/lessons.md`** and follow every rule that applies. Each one was a real bug found in review.
- **Code rules:** follow `.claude/CLAUDE.md`:
  - doc comments with Arguments, Returns and Errors;
  - comments explaining Rust-specific constructs for a Python-expert reader;
  - no `.unwrap()` outside tests;
  - `thiserror` errors;
  - no emoji.
- **Changelog:** one entry per task or issue, with `## Added`, `## Changed` and `## Notes`. Name it `changelog/<UTC ts>-m<N>-task-<NN>-<slug>.md` for a milestone task (letter tasks use `07a`), or `changelog/<UTC ts>-issue-<N>-<slug>.md` for an issue outside a milestone, such as a burndown issue or a follow-up. Get the timestamp from `date -u +%Y%m%dT%H%M%SZ` (compact, for example `20261130T101500Z`). Existing entries with other timestamp forms are not renamed.
- **Test databases:** each DB test starts a throwaway Postgres container, so Docker is needed. Re-run a failing test alone before concluding the failure is yours.
- **Builds:** build and test with `SQLX_OFFLINE=true`, which the justfile exports. Never set `DATABASE_URL` while building.
- **Browser tests** (`just test-ui`) use rustwright. Leave `RUSTWRIGHT_CHROMIUM` unset.
- **No real infrastructure details anywhere:** no real hostnames, domains, cluster names, IPs, personal names or emails in files, tests, commits or issues. Use placeholders such as `alice`, `example.com` and `example.internal`.

## Gates: fast before every push, heavy once after the review passes
Run every gate through `tools/agentic/gate.sh`. It takes the cross-worktree lock for heavy gates and applies a hard timeout.

The review bot answers within about a minute, so a heavy gate run before each review round is mostly spent on a head the review then sends back. The order (pgrace, 2026-12-12):

1. **Fast gates before every push**, including the first one and every review-round fix:
   ```
   tools/agentic/gate.sh fmt
   tools/agentic/gate.sh lint
   tools/agentic/gate.sh dylint               # the lint is at deny
   tools/agentic/gate.sh narrow --lib -- <filter>   # the tests of the code you changed
   tools/agentic/gate.sh release              # if you touch a file in gate.sh's release_paths (seconds, no lock)
   tools/agentic/gate.sh agentic              # if you touch anything under tools/agentic/ (about a minute, no lock)
   tools/agentic/gate.sh worker               # the reader's Node tests (tests/read_worker/), if you touch the reader
   ```
   Then push, open or update the PR, and hand back so the coordinator can request the review. Don't run the heavy gates on a head that has not been reviewed clean.
2. **Review-round fixes** get the fast gates again, then a push and a re-review. No heavy gates on an intermediate head.
3. **Heavy gates once the reviewer has nothing left to flag** (the coordinator tells you, or the round cap is reached), on that exact head:
   ```
   tools/agentic/gate.sh test
   tools/agentic/gate.sh test-ui              # if you touch the console or tests/ui_e2e/
   tools/agentic/gate.sh mcpjam               # the MCPJam scenarios, tests/mcpjam/
   tools/agentic/gate.sh build-release       # if the PR touches src/, Cargo.toml, Cargo.lock, build.rs, migrations/ or the Dockerfile (the image's release build)
   ```
   Report the counts. If one fails, fix it, run the fast gates, push, and the coordinator asks for one more review of the fixed head; then the heavy gates run on that head. **At the review round cap** there is no further review: the fix gets the fast gates and a fresh heavy run on the fixed head, and the coordinator merges it.
4. **Nothing merges unless every gate, fast and heavy, passed on the exact head being merged.** `merge-reviewed.sh` does not check gates: the coordinator checks the gate records (`target/gate-records/<head12>.jsonl`). A head whose only later change is `claims.json` or the PR description keeps its gate results.

The PR body's Validation section says which gates ran on which head, and that the heavy gates are pending until they have run.
- **Docs-only changes skip the gates, never the review** (pgrace, 2026-12-13). When everything a PR changes against `origin/main` is prose (`.md`, `.markdown`, `.txt`, `.rst`, `.adoc`, `.doc`, `.docx`) or `claims.json`, `gate.sh` skips every gate but `release` and `agentic`. It prints `gate.sh: skipping <gate>: the change against origin/main is docs only (...)`, exits 0 at once and records `skipped: "docs-only"`. Run the gates as usual: the skip records are the head's gate results, so step 4 holds and nobody waits for heavy gates or for a `test` run. The review bot still reviews such a PR, and it merges only once the reviewer is clean. Prose that a test reads is not docs here, and changing it runs the gates: anything under `src/`, `tests/`, `migrations/` or `skills/` (tests/skills.rs checks the skills), `docs/reference/tools.md` (generated, and compared by a test) and `docs/operations.md` (read by a test and the release suite). The list is `docs_tested_paths` in `gate.sh`. Add a path there when a new test reads prose. A docs-only push to `main` builds no image either: the image workflows have the same filter.
- **Tooling-only changes run only the agentic suite** (pgrace, 2026-12-13). When everything a PR changes is docs (as above) or tooling (`tools/agentic/` and `.github/`, the list is `tooling_paths` in `gate.sh`), with at least one tooling file, the same gates skip and record `skipped: "tooling-only"`. No Rust, JavaScript or MCP gate reads those files: `fmt` and `lint` check Rust and the embedded JavaScript only. `test` is the exception: it still runs the agentic suite (and the release suite when its files change) first, prints `gate.sh: test runs only its suites: ...`, fails if a suite fails, and skips only the Rust run. Run `gate.sh agentic` (or `gate.sh test`) for such a change. The review is still required. A push to `main` that touches only `tools/agentic/` (and docs) builds no image; a `.github/` change still builds.
- **`lint`** also syntax-checks every JavaScript file the binary embeds (`src/http/ui/`, `src/http/read/`) as an ES module with `scripts/check-js.sh` (#1057), before clippy starts. A broken string in a console script breaks its whole page and only `test-ui` used to catch it; this takes about a second and needs no browser. It needs `node` and fails without it (unlike `worker`, which skips). A failure names the file and shows node's message.
- **`dylint`** runs the `uninstrumented_fn` policy lint (`docs/contributing/policy-lints.md`). The lint is at deny: a new function needs `#[instrument]` or a reason-bearing exemption, and the gate must exit 0 before you push. The first run builds the lint library (minutes). `just dylint` touches the crate roots itself, so you never need `touch src/lib.rs` to get a re-lint, and it fails a run that exits 0 without having checked `okf_mcp` (#1263): a green `dylint` run now means the crate was linted.
- **`mcpjam`** replays the MCPJam swarm goals as fixed MCP tool calls (`tests/mcpjam/README.md`) against a server built from your checkout, on a throwaway Postgres. It needs Docker and Node 22+, and must exit 0 on the reviewed head before merge. A red scenario is a change in what the server stores or answers: fix the server, or, if the change is intended, the scenario.
- **`build-release`** runs the Dockerfile's build step, `cargo build --release --locked --bin okf-mcp`, with the rustc the Dockerfile pins (`cargo +<version>`). The dev and test profiles do not show every compile error: rustc's query depth limit on a deep async future appeared only in the release build, and no image built for a day (#1227). `cargo check --release` does not show it, and a newer rustc did not either. It takes 2 to 5 minutes warm and needs the pinned toolchain installed (`rustup toolchain install <version>`). Run it for every change that touches `src/`, `Cargo.toml`, `Cargo.lock`, `build.rs`, `migrations/` or the `Dockerfile`; skip it for docs, `tests/` only, `tools/`, `scripts/` and the reader.
- **`release`** runs `scripts/test_release.py`, the release tooling's tests, against a fixture repository with a fake cargo and gh. It takes seconds and needs no lock. `gate.sh test` runs it for you, before the long run, whenever your change against `origin/main` touches the files in `release_paths` (the list in `gate.sh`, the one place that names them), and fails the gate if it fails; when it cannot compute the merge base it runs the suite rather than skip it. Look for the `gate.sh: running the release suite` or `gate.sh: skipping the release suite` line. Run `gate.sh release` yourself while iterating on those files. PRs have no CI, so nothing else runs it (#1135).
- **`agentic`** runs `tools/agentic/tests/run.sh` (`just test-agentic`), this tooling's own tests: stub `gh`, a fake clock and throwaway git repositories, so no Docker, cargo build or network. It takes about a minute at 4 jobs, has a 5 minute limit (`AGENTIC_TIMEOUT_AGENTIC`) and takes no lock, so it can run while another worktree holds the gate lock. Extra arguments are test-name substrings (`gate.sh agentic gate_`). Run it for every change under `tools/agentic/`. `gate.sh test` runs it for you, before the long run (and before the release suite), whenever your change against `origin/main` touches a file under `tools/agentic/` (`agentic_paths` in `gate.sh`), printing `gate.sh: running the agentic suite before test: <why>` or `gate.sh: skipping the agentic suite: <why>`, failing the gate (`gate.sh: the agentic suite failed (exit N), so test did not run`) when the suite fails, and running it when git cannot answer (#1221). That is not recursive: the suite runs `gate.sh` only in throwaway repositories with a stub `just`.
- **Exit 124 means a test hung.** It is neither a pass nor an ordinary failure, so find the stuck test before anything else (the script prints how).
- **Flaky tests retry once inside the run** (`retries = 1`, `.config/nextest.toml`). A test that passes on its second try shows as `TRY 2 PASS` and in the summary's flaky count. It is not a clean pass:
  - paste every FLAKY line into your report;
  - a flaky test that already has an open issue (search `gh issue list --search "<test name>"`) needs nothing more;
  - a flaky test with no open issue may be a race your change introduced. Run it narrowly a few times (plain repeats, no stress loops), and either fix it or report it as a candidate follow-up with what you found.
- **One green heavy run on the reviewed head is enough.** Don't re-run a green gate to collect more evidence unless your brief asks for it. A round that changes only the PR description or `claims.json` needs no gate run.
- **Wait for a long gate before you hand back.** Wait with one bounded wait (Monitor, or a single `timeout`-bounded `until` loop whose PID you record), never by handing back mid-gate.
- **Bound every wait.** Never run tests outside `gate.sh`, and never wait on a background job without a bound.
- **Tests you write that hold a lock or wait on another task** wrap the wait in `tokio::time::timeout`.

## Shared machine
- Write logs only inside your worktree, for example `target/i<N>-logs/`, and take test counts from your own logs.
- Never kill processes by pattern (`pkill -f`, `killall`). Kill only PIDs you started.
- Don't start extra parallel builds.

## When main moves
Run `git merge origin/main`. Never rebase or force-push. Keep both sides of a conflict, then re-run the fast gates before pushing. A catch-up merge with no conflict may be pushed and reviewed without a gate run, but it is a new head: if it is the head to be merged, the fast and heavy gates both run on it before merge (step 4 under "Gates"). The review bot skips a PR that is behind `main`.

**Before asking for a review or a re-review** (`/prrb`), always bring the PR up to date with `main` first: merge `origin/main`, run the fast gates if the merge had conflicts, push, and only then ask. The bot skips a PR that is behind `main`, so a request made before that is wasted.

## Design-only start
A coordinator may start you while the previous issue's PR is still in review. Your brief then says **design-only**. Until the coordinator says go:
- read the issue, the code and the plan;
- write your design;
- you may draft code and tests in your worktree;
- run no `gate.sh` gates, no cargo builds or tests, and no Docker;
- don't push or open a PR.

Report the design (approach, files, tests, open questions) in one hand-back and wait. When the coordinator says go, merge `origin/main` first, because the previous PR has just merged, then build, gate and push as usual.

## The agentic test suite
`tools/agentic/tests/run.sh` runs 4 tests at a time (`AGENTIC_TEST_JOBS=1` for one at a time) and takes a name-substring filter (`run.sh watch_stalled`); keep the suite well under its 300 s cap (about a minute), and give a new test's waits configurable, small values.

## Review replies
When you address a review, reply in each inline thread (as a reply to that comment), not only in a top-level comment. `merge-reviewed.sh` refuses to merge while any reviewer thread has no reply. Keep the PR description and its claims in step with the final code after every round.

## Review rounds
A PR gets at most 3 review rounds from the bot (`AGENTIC_MAX_REVIEW_ROUNDS`); a round is a distinct reviewed commit, so a duplicate review of one head is not another round.
- In rounds 1 and 2, address all comments.
- In the final round (round 3), fix only correctness, security and data-loss findings. File everything else (style, extra tests, wording, refactors) as a follow-up issue labelled `review-followup`, and reply in each thread with the issue link.
- Then the coordinator merges with no further review request.

## When done
- Don't merge.
- End commit messages with the attribution line the coordinator gives you, and use `Closes #<N>` in the PR body.
- Report:
  - the PR URL and head SHA;
  - gate results, with test counts from your own logs;
  - plan divergences, and which plan sections you corrected;
  - what you verified by reverting a fix to see its test fail.
- **Cite the gate record, don't retype counts (#1397).** Every `gate.sh` run appends a JSON line (head SHA, dirty flag, exit code, times, environment, per-mode test counts, flaky test names) to `target/gate-records/<first 12 of HEAD>.jsonl`, and prints a `gate.sh: record: ...` line. In the PR body's Validation section and in your report, name that file and the head SHA, and copy counts from the record (`jq -c 'select(.kind == "gate") | {gate, exit, passes}' <file>`), so an audit can check them against the head. The record is local (`target/` is not committed; `remove-worktree.sh` copies records and logs that name a flaky test to `<git-common-dir>/gate-records/<branch>/` before it cleans, see the README): paste the relevant lines into the PR body. A gate run with a dirty tree is marked `dirty`, and one during which HEAD or the tree changed (a commit, merge or edit while it ran) has `changed_during_run: true` and a warning; the gates you cite must be on the pushed head, with `dirty` false and `changed_during_run` false.
- **Recorded revert and repeat checks.** To show a test fails without the fix, run `tools/agentic/gate-check.sh mutate --revert <file> [--to <ref>] <gate> [args]` (or `--patch <file>`): it needs a clean tree, applies the mutation, runs the gate, restores the tree, and records the outcome (`failed_as_expected` or `unexpected_pass`) with the head SHA. To show a test is stable, run `tools/agentic/gate-check.sh repeat <N> <gate> [args]` (plain repeats, no stress) and cite its record. Cite these records instead of describing the check by hand.
- **Settle every risk you name before the review sees it.** If your report or PR names a residual risk, a gap, an untested case or a claim stronger than its evidence, either fix it in this PR or say in the PR body why it is out of scope (and list it as a candidate follow-up). The review bot reliably flags a risk the PR names but leaves open, and a review round costs 15-40 minutes (#1183 took two such rounds). Word claims no stronger than the tests behind them.
- Keep your context: the coordinator will message you when the review lands.
- Don't hand back while your own background work is still running: finish, push, then report.
