# Issue 1057: `just lint` syntax-checks the embedded JavaScript

- `scripts/check-js.sh` parses every `.js` file under `src/http/ui/` and `src/http/read/` (the two trees `build.rs` embeds) as an ES module with `node --input-type=module --check`, recursively. It names the file and prints node's message on a syntax error, tries every file, then exits 1. About one second for 72 files.
- The `lint` recipe in the justfile runs it first, so `gate.sh lint`, a bare `just lint` and the release scripts' lint all run it.
- A missing `node` fails the step (the gate must not pass without looking), unlike `just test-worker`, which skips.
- Tests: four in `tools/agentic/tests/run.sh`; `scripts/test_release.py` stubs the script in its fixture.
- Docs: AGENTS.md, `tools/agentic/README.md`, `brief-common.md`, `lessons.md`.
