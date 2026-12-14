# Tooling-only changes run only the agentic suite

pgrace asked, 2026-12-13 (after #1640's docs-only skip), that changes to the
agentic tooling and workflows not run the Rust test suite or mcpjam. None of
those gates reads these files.

## What changed

- `tools/agentic/gate.sh`: `classify_change` replaces `docs_only_change`. A change
  whose files are all docs or tooling (`tooling_paths`: `tools/agentic/*`,
  `.github/*`), with at least one tooling file, is `tooling-only`. The docs-only
  gates skip it with `skipped: "tooling-only"`. `test` is the exception:
  1. It prints `gate.sh: test runs only its suites: ...`.
  2. It runs the agentic suite (and the release suite) as before, and fails if one
     fails.
  3. It skips the seed and the Rust run, and records `skipped: "tooling-only"`.

  Prose is docs wherever it is, so `tools/agentic/*.md` alone stays docs-only. The
  "cannot tell" fall-backs still run the gate.
- `image.yml`, `maintenance-image.yml`: `tools/agentic/**` is ignored too. A
  `.github/` change still builds, so a broken workflow shows at once.
- `brief-common.md`, `tools/agentic/README.md`, `AGENTS.md`, `gate-record.sh`
  header: document it.

## Tests

Six new agentic tests:
- a tooling-only `test` runs only the agentic suite;
- a failing suite fails it;
- a workflow-only `test` runs no suite;
- the other gates skip;
- `scripts/` is not tooling;
- tooling prose counts as docs.

Agentic suite: 298 passed, 0 failed.
