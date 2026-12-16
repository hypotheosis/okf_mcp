# Optimistic concurrency: expected_revision on writes, revision on reads (issue #1677)

## Added
- `expected_revision` (optional integer) on `edit_document`, `replace_body`, `set_frontmatter`,
  `delete_concept` and `move_concept` (checked on the source path). The write is refused with a
  `Conflict` (`ConflictFile { path, base_revision: expected, current_revision: published }`),
  storing nothing, unless the expected revision is the path's published revision and, when the
  changeset already has an entry for the path, that entry's base. The entry's base is never moved.
- `revision` on `get_concept`, `read_document` and the REST document and concept reads: the
  published revision, or through a changeset the base the shown content was built on (the entry's
  base, a stale replayed entry included; null for a path only the changeset creates).
- `Overlay::shown_revision`, `View::revision` and `OpOutcome::expecting`.
- Tests in `src/mcp/expected_revision_tests.rs`, including a hegel property test of two clients
  doing read, compute, write, publish with no lost update.

## Changed
- `apply_staged` (`src/write.rs`) extends the `OpOutcome::expected` check, which `revert` already
  used, with the existing-entry rule; `revert` is unchanged because it sets `rebased`.
- `docs/reference/tools.md` regenerated.

## Notes
- There is no `expected_revision: 0` sentinel for create: `create_concept` already refuses an
  existing path and a concurrent create conflicts at publish (tested).
- The struct literals of the five params in existing tests gained `expected_revision: None`.
