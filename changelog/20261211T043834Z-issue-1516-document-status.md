# Issue 1516: document status versus changesets and history

`README.md` gains "Document status versus changesets and history" at the end
of Writing / Changesets. It separates three things that are easy to call
"draft": an unpublished edit (a changeset), the optional frontmatter `status`
(draft, stable, deprecated), and published revisions (`history`, `revert`).

Decision: docs only. The meanings of the three statuses are given as a
suggested convention, with a note that the OKF format may define them further
and the server knows only the three names and the behaviours listed. No
promotion workflow is described, because none exists. Nothing in `status`,
lint, the schema, the approval flow or any tool changed, and
`docs/reference/tools.md` and `src/mcp/reference.rs` are untouched.

Behaviours stated, each checked against the code on main:

- `lint` warns on a value other than the three (`src/okf/analysis/lint.rs`).
- `search` has a `status` filter and ranks deprecated last (`src/okf/search.rs`).
- `oldest` skips deprecated and reads a missing, empty or non-string status as
  `stable` for the report only (`src/okf/analysis/oldest.rs`).
- Review outcomes are not stored in `status` (`skills/okf-review-oldest/SKILL.md`).
