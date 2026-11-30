# Issue 1285: brief-common.md names the changelog form for issue work

`tools/agentic/brief-common.md` gave only the milestone changelog name and a dashed
timestamp command, so implementers on issue work chose a form themselves.

## Added

- The issue form `changelog/<UTC ts>-issue-<N>-<slug>.md` in the Changelog bullet.

## Changed

- The bullet names one timestamp command, `date -u +%Y%m%dT%H%M%SZ` (compact), replacing
  `date -u +%Y-%m-%dT%H-%M-%SZ`. On main (at 4167ba49) the last 50 entries are all compact; of the
  last 100, 97 are compact and 3 are release-script names.
- The bullet says existing entries with other timestamp forms are not renamed. The
  `## Added`, `## Changed` and `## Notes` guidance is kept.

## Notes

- Measured on main at 4167ba49, 686 entries: by form 280 milestone, 217 issue, 189 other
  (plans, analyses, releases); by timestamp 116 compact, 367 dashed, 203 date plus compact time
  (`2026-10-27T014412Z`, which includes the release script's names).
- No script or test validates changelog names. `scripts/release.py` writes its own
  `<date>T<HHMMSS>Z-release-v<N>.md` names; left as is, it is outside this bullet's scope.
- `.claude/CLAUDE.md` says only to date-and-timestamp entries; consistent, unchanged.
- Doc only; no code changed.
