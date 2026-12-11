# Agent coordination: design and implementation plan

Adds the design and the implementation plan for agent coordination:
presence, rooms and mentions that let agents working for different people
on one catalog coordinate through it, in any MCP client.

## Added

- `docs/superpowers/specs/2026-12-11-agent-coordination-design.md`
  (Decisions 1-12): Postgres in the catalog's own store rather than Redis
  Streams; open rooms with mentions; pull-only delivery by piggybacking a
  notice line on tool results; message text as untrusted content;
  harness adapters (a Claude Code hook) as optional recipes.
- `docs/superpowers/plans/2026-12-11-okf-mcp-agent-coordination.md`:
  twelve tasks, from migration `catalog/0020` to an end-to-end test across
  two replicas on a separate store.

## Notes

- Planning decisions P1-P7 corrected the spec (feature flag off by
  default, session keys from the MCP session digest, per-user cursors, a
  new untrusted-content notice, mention eligibility, piggyback watermarks,
  tool annotations); the corrections are dated notes in the spec.
