# Issue #1290: file-inventory claims and PR file counts include the ledger commit

Date: see the file name (UTC).

## Added

- A rule in `tools/agentic/lessons.md` (Process): a file-inventory or scope
  claim, and the PR description's file count, must describe the final PR diff
  (`git diff --name-only origin/main...HEAD` after the claims ledger commit),
  including `claims.json`, or must name the pre-ledger commit they cover.

## Changed

- Nothing else. `brief-common.md` is unchanged: its claims and description
  rules point at lessons.md, which every implementer already reads.

## Notes

- Brooke flagged the miscount on PRs #1280 and #1289 on 2026-11-29.
- The same line belongs in the `github-issue-to-pr` skill's audit step in
  pg-skills; that is out of scope here and is a recommended follow-up.
