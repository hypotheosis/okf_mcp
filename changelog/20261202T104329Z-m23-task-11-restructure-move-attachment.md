# M23 task 11: restructure carries attachments; `move_attachment` (issue #1379)

## Added

- `move_attachment(changeset, from, to_concept, filename?)`: moves one attachment
  to another concept's `.files/` folder and relinks every inbound link. It is an
  attachment op (P3) and, in a catalog that is not ready, runs the readiness check
  and refuses as `attach` does (P9). It refuses, before writing, a source that is
  not an attachment or is missing, a target that is not a concept or lies in a
  `.files` tree, a name that is not one segment, the same path, and any existing
  file at the target (it never replaces one). The manifest is renamed untouched,
  so its digest and incarnation do not change and no blob is added, orphaned or
  double-referenced. The tool is hidden when `[attachments]` is disabled.
  Tool count is now 51.
- `relink::rewrite_links_many` and `OpOutcome::record_rewrites_many`: apply several
  redirects in one pass, reading and writing each markdown file once.
- `ops::move_attachment` in `src/okf/ops/moves.rs`.
- Tests: `src/attachments/restructure_tests.rs` (end to end through the tools and
  `write::apply`, then publish, read back, revert and discard), plus unit tests in
  `moves.rs`, `delete.rs` and `relink.rs`.

## Changed

- `move_concept` relinks links to the concept's attachments as well as to the
  concept, keeping each link's style; index and log edits replay at publish.
- `delete_concept`: a link to one of the concept's attachments blocks the delete
  like a link to the concept (`StillLinked`); log links to them are unlinked.
  The manifests are deleted with the concept; blobs stay for history.
- The replay of `Relink` and `Unlink` accepts an attachment path as the source.
- `split_concept` leaves attachments with the original; the tool descriptions say
  so, and `move_concept` and `delete_concept` descriptions mention attached files.
- `mcp::restructure` is `pub(crate)` so tests can call its tools.
- Plan Task 11 carries a dated `Corrected (issue #1379)` note.

## Notes

- Behaviour is unchanged when `[attachments]` is absent or disabled, or the
  catalog is not ready (no attachment is listed, moved or deleted then).
- Review fix: `rewrite_links_many` resolves each link once against the moved
  document's old path and applies every redirect to that resolution
  (`rewrite_text_many`). Before, the attachment redirect re-read a
  fragment-only self-link (`[Ports](#ports)`) against the old path and wrote a
  link to the deleted concept. Covered by a unit test, a property test
  (`rewrite_links_many` never leaves a link to a moved-away path) and the
  end-to-end move test.
- Test counts for the final head: 4462 tests passed in each of
  `OKF_TEST_STORE=same` and `separate` (20 skipped).
- Review round 2: `rewrite_text_many` reports which redirects matched while it
  rewrites, so each document is parsed once per move, not once per redirect
  plus one. A hegel property test checks output and attribution equal the
  per-redirect passes.
