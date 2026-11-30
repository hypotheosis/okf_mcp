# Issue #1161: `index` on a folder its parent index doesn't list adds the listing

## Changed
- `describe_folder` (`src/okf/ops/log_index.rs`): when the folder exists but its
  parent `index.md` has no listing for it (for example after `discard` of the
  parent index dropped the one `create_concept` wrote), it adds
  `* [<Folder>](<name>/) - <summary>` through `insert_folder_listing`, recording
  the same replayable `ListBullet` as `ensure_index`. It no longer refuses and
  sends the agent to a free edit of the parent index.
- `index`'s tool description and `docs/reference/tools.md` say so.

## Unchanged
- A listing whose link does not resolve still refuses and points to
  `repair_indexes`; the root and a missing folder are still refused.

## Tests
- Unit: listing added as a `ListBullet`, absolute-href parents, replay onto a
  parent that changed meanwhile, missing folder, kept refusals.
- MCP level: discard then describe publishes; two sessions both publish with the
  second's listing replayed.
- `tests/mcpjam` scenario: create, discard the parent index, `index`, publish.
