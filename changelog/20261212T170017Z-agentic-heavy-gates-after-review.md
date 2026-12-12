# Agentic workflow: heavy gates run once, after the review passes

## Changed
- `tools/agentic/brief-common.md` "Gates": fast gates (`fmt`, `lint`, `dylint`, a narrowed test run, plus `release`, `agentic` or `worker` when their files change) run before every push and every review request. The heavy gates (`test`, `test-ui` when relevant, `mcpjam`, `build-release`) run once, on the head the reviewer has passed (or at the round cap). A failed heavy gate is fixed, fast-gated, pushed and reviewed once more.
- Nothing merges unless every gate passed on the merged head. The coordinator checks `target/gate-records/<head12>.jsonl`, since `merge-reviewed.sh` does not check gates.
- `AGENTS.md` "Gate order" and the coordinator flow in `tools/agentic/README.md` (new step 5a; step 6 checks the gate records) say the same.
- A catch-up merge of `main` with no conflicts needs no gate run before the push.

## Notes
- Decided by pgrace on 2026-12-12. The review bot answers within about a minute, so on PR #1621 each round's roughly 15-minute heavy run landed on a head the review then sent back.
- The same order is written into the github, forgejo and zidane workflow skills in pg-skills.
