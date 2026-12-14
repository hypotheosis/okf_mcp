# Docs-only changes skip the gates and the image build

pgrace asked, 2026-12-13, that a change touching only documentation (markdown, txt,
doc and the like) or `claims.json` run no test gates and wait for no CI tests,
while the review bot still reviews it.

## What changed

- `tools/agentic/gate.sh`: before the seed and the lock, every gate but `release`
  and `agentic` checks whether the change against `origin/main` (committed, staged,
  unstaged and untracked) is docs only. "Docs only" means every file is prose (`.md`,
  `.markdown`, `.txt`, `.rst`, `.adoc`, `.doc`, `.docx`) or `claims.json`. If so, the
  gate prints `gate.sh: skipping <gate>: ...`, exits 0 and records
  `skipped: "docs-only"`. Prose that a test reads is not docs (`docs_tested_paths`):
  `src/`, `tests/`, `migrations/`, `skills/` (checked by `tests/skills.rs`),
  `docs/reference/tools.md` (generated, compared by `src/mcp/reference.rs`) and
  `docs/operations.md` (read by a test and the release suite). The check fails
  closed: no change, no merge base, a git failure or a quoted name runs the gate.
  `AGENTIC_DOCS_SKIP=0` turns it off.
- `tools/agentic/gate-record.sh`: gate records have a `skipped` field, and the
  summary line ends `skipped (docs-only)`.
- `tools/agentic/gate-check.sh`: always runs gate.sh with `AGENTIC_DOCS_SKIP=0`, so
  a repeat or mutation check is never a skip.
- `.github/workflows/image.yml`, `maintenance-image.yml`: a push to `main` that
  changes only those prose types or `claims.json` builds no image. `src/**` and
  `migrations/**` always build. Release tags always build, since GitHub ignores paths
  filters on tag pushes.
- `tools/agentic/brief-common.md`, `tools/agentic/README.md`, `AGENTS.md`: document
  the skip, and that the review is still required.

## Tests

Ten new tests in `tools/agentic/tests/run.sh` (the skip and its record, every
skippable gate, an uncommitted doc, code plus docs, prose tests read, no change, a
missing merge base, release and agentic still running, the override, and
gate-check). The harness sets `AGENTIC_DOCS_SKIP=0` for the older tests, which
commit `.txt` files. Agentic suite: 292 passed, 0 failed.
