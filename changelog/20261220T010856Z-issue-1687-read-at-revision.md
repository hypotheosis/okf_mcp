# Read a document as it was at a revision (issue #1687)

## Added
- `revision` on `get_concept` and `read_document`: the document's text and
  frontmatter as published at that revision (the number `history` lists, or
  one a read returned), with `revision` echoed back. The same option is a
  `?revision=` query on the REST concept and document routes.
- The read goes through `store::history::content_at` and the same result
  builder as a current read, so frontmatter, title, `section`, `raw` and the
  outline behave as they do for the current text.
- Tests in `src/mcp/revision_read_tests.rs`: success with frontmatter, a
  `delete` revision, a missing revision, a path that never existed,
  `revision` with `changeset` or `links`, the REST routes, and a property
  test that publishes a series of bodies and reads every revision back.

## Changed
- `history::candidates` is `pub(crate)`, so a revision read spells paths as
  `history` does (as written, then with `.md`).
- `docs/reference/tools.md`, `docs/operations.md` (REST routes) and the
  investigator contract snapshot carry the new argument.

## Notes
- Access is `history`'s: the read set, an admission per catalog, and the
  suspended-catalog and unlock rules of `ToolContext::admit`.
- A missing revision, a revision that deleted the path, and a path that
  never existed are all `RevisionNotFound` naming path and revision (404 on
  REST). Stored bytes that are not UTF-8 are refused.
- `revision` with `changeset` is refused (a draft has no published
  revision), as is `revision` with `links`, because links and backlinks
  describe the current catalog. `attachments` is empty for a revision read.
- `read_document` keeps its index, log and `AGENTS.md` restriction.
- The optional `at` timestamp is not implemented here.
