# Provision an isolated, seeded catalog per live MCPJam swarm session (okf side)

## Added

- `just mcpjam-swarm <goalId> [--sessions N] [--keep] [--dry-run]`
  (`tests/mcpjam/src/swarm.ts`, `swarm-cli.ts`). It creates N temporary catalogs
  with the REST admin API, seeds each with the fixtures of every swarm goal
  (including `/infra/ntp.md`), creates N write keys that each reach only their
  own catalog (as default), verifies that isolation over MCP, and tears down:
  keys revoked, then catalogs deleted. Teardown runs on success, failure and
  Ctrl-C; a partial setup failure tears down what exists. Both clients refuse to
  delete or revoke anything this run did not create.
- `--dry-run` calls nothing. `--keep` skips the normal-path teardown and prints
  what was left (names and key ids only).
- `tests/mcpjam/scenarios/swarm.test.ts`: setup order, teardown after a failure
  at each step, `--keep`, `--dry-run` making no HTTP call, the guard, no secret in
  output, and a real round trip against the suite's server.
- A "Live swarm" section in `tests/mcpjam/README.md`.
- `tsx` 4.20.6 as a dev dependency of `tests/mcpjam`, to run the script.
- The isolation check counts a foreign read as refused only when the server answers
  `CatalogNotSelected` (`checkForeignRead`, `OUT_OF_REACH`). Any other error, such as an
  internal or argument error, fails verification as unproven, so `--keep` and the
  ready hook never follow an inconclusive check (Brooke on #806). Tests cover the
  refusal, a successful foreign read and four other error kinds.
- Each admin request (`CatalogAdmin`, `KeyAdmin`) has a deadline, `REQUEST_DEADLINE_MS`
  (30 s), that covers reading the answer. Setup requests also stop on Ctrl-C. Cleanup
  requests ignore Ctrl-C and get their own deadline, so a stalled request cannot block
  teardown, and the remaining resources are still attempted. `untilAborted` stops
  waiting on the seed, verify and ready hooks on Ctrl-C (Brooke on #806).
- The key's read of its own seed retries `NotFound` within `VISIBILITY_WINDOW_MS`
  (5 s), because a replica can miss the seeding publish briefly (`readOwnSeed`).
  Foreign reads stay strict.
- Tests: a stale own read that becomes visible, the window running out, a
  non-NotFound error failing at once, a create past its deadline, Ctrl-C during a
  stalled create, and Ctrl-C during a stalled seed. Each test checks that the
  confirmed catalogs are deleted.

## Changed

- Nothing in the server or the deterministic suite.

## Notes

- The MCPJam side (environments, launch, polling) is NOT built. MCPJam's
  preview API gives an environment no URL or header; per-session servers would
  need saved servers, server groups (create-only, no delete) and ad-hoc
  environments (no documented removal), so a full automated teardown is not
  possible. The README records the findings with doc URLs and the manual wiring.
  `Hooks.onReady` and `KeyAdmin.secretOf` are the extension points.
- The session keys' secrets are never printed or written, so a run cannot hand
  them to a human; that is why manual wiring mints fresh keys on kept catalogs.

Related: #759.
