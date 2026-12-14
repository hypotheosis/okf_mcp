# AGENTS.md

Instructions for AI coding agents working in this repository, whatever the harness.

## Code rules

The Rust code rules (style, documentation, error handling, testing and the pre-commit checklist) are in [`.claude/CLAUDE.md`](.claude/CLAUDE.md). They apply to every agent, not only Claude Code.

## Agentic development tooling: use it, don't reinvent it

Shared tooling for agent-driven work lives in [`tools/agentic/`](tools/agentic/README.md). **Use these tools instead of writing your own scripts, watchers, loops or ad-hoc commands for the same jobs.** They hold lessons paid for in real incidents. A home-made replacement drops those lessons, for example the hard timeouts that stop a hung test from stalling work for hours.

| Job | Use | Not |
|---|---|---|
| Running `fmt`, `lint` (clippy, rustdoc and a `node` syntax check of the console JS), `test`, `test-ui`, `dylint`, `worker` (the reader's Node tests), `build-release`, `release`, `agentic` (this directory's own tests), `mcpjam` or a narrow `cargo test` (`test` also runs the release suite when the change touches a file in `release_paths` in `gate.sh`, #1135, and the agentic suite when it touches `tools/agentic`, #1221); every gate but `release` and `agentic` skips, exits 0 and records `skipped: "docs-only"` when the change touches only prose or `claims.json` (`skipped: "tooling-only"` when it also touches `tools/agentic/` or `.github/`, where `test` still runs the agentic suite), though the review is still required | `tools/agentic/gate.sh <gate>` (hard timeout, exit 124 means a hang; `lint`, `test`, `test-ui` and `dylint` also take the shared lock, while `fmt`, `worker`, `release`, `agentic` and `narrow` don't, so you can iterate while another worktree runs the suite) | bare `just test`, `cargo test` or your own `flock` / `timeout` wrapper |
| Recording what a gate run proved, for a PR's Validation section | the record `gate.sh` writes on every run, `target/gate-records/<head12>.jsonl` (head and dirty flag from before the gate started, `changed_during_run`, exit, environment, per-mode counts, flaky names); cite that file and the head SHA, only from records with `dirty` false and `changed_during_run` false, with its lines pasted in the PR body, not retyped counts. For "this test fails without the fix" and "stable over N runs": `tools/agentic/gate-check.sh mutate ...` and `repeat ...` (#1397) | hand-typed counts, exit codes and revert or repeat results |
| Waiting for the review bot on a PR | `tools/agentic/watch-review.sh <pr>` | polling loops or `sleep` |
| Merging a reviewed PR | `tools/agentic/merge-reviewed.sh <pr>` (checks the review, thread replies and merge state) | `gh pr merge` directly |
| Detecting hung test or gate processes while coordinating | `tools/agentic/watchdog.sh` in the background | waiting on an agent's report |
| Noticing an agent that went quiet while you wait for its report | `tools/agentic/expect.sh start <worktree> [label]` when you start it or send it back, `done` when it reports; the watchdog flags an idle worktree | waiting on an agent that has silently stopped |
| Briefing an implementation agent | a short task brief plus [`tools/agentic/brief-common.md`](tools/agentic/brief-common.md) | rewriting the shared rules into each brief |
| Avoiding known classes of bugs | [`tools/agentic/lessons.md`](tools/agentic/lessons.md); add a rule when a review finds a new class | relearning them in review |

If a tool is missing a feature you need, extend it in `tools/agentic/` in a PR, so every agent gets the change. Don't keep a private copy.

## Workflow summary

- **One PR per sub-issue.** Each sub-issue gets its own git worktree (`.worktrees/okf-mcp-<N>`) and its own PR. The milestone's plan under `docs/superpowers/plans/` is authoritative. Where the code has to differ, correct the plan in the same PR.
- **Merging.** Every PR is reviewed by the review bot (`brooke-reviews`), and every inline comment gets a reply in its thread before the PR merges.
- **Review rounds.** A PR gets at most 3 review rounds (`AGENTIC_MAX_REVIEW_ROUNDS`). In rounds 1 and 2, address all comments. In the final round (round 3), fix only correctness, security and data-loss findings; file everything else (style, extra tests, wording, refactors) as a follow-up issue labelled `review-followup`, and reply in each thread with the issue link. Then the coordinator merges with `merge-reviewed.sh`, with no further review request.
- **Overlapping the next issue.** A coordinator working through issues one at a time may start the next issue's implementer while the current PR is in review, but only **design-only** (`tools/agentic/brief-common.md`, "Design-only start"): reading, design and drafted code, with no gates, builds or Docker. Only the PR in review uses the gate lock. The coordinator says go once the current PR merges.
- **Gate order.** Fast gates (`fmt`, `lint`, `dylint`, a narrowed test run) before every push and every review request; the heavy gates (`test`, `test-ui` when relevant, `mcpjam`, `build-release`) once, on the head the reviewer has passed (or at the round cap), before merge. Nothing merges unless every gate passed on the merged head (`tools/agentic/brief-common.md`, "Gates"). Ask for one green heavy run, not repeated runs as evidence. Flaky tests retry once inside the run (`.config/nextest.toml`), and implementers report every FLAKY line.
- **Keeping branches current.** When `main` moves, merge `origin/main` into the branch. Never rebase or force-push. Before every request for a review or a re-review (`/prrb`), bring the PR up to date with `main` first (merge `origin/main` and push). The review bot skips a PR that is behind `main`.
- **No real infrastructure details** in files, tests, commits or issues. Use placeholders such as `example.com`.
