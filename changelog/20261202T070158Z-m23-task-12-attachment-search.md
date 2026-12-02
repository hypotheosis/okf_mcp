# M23 Task 12: search over attachment text (issue #1380)

## Added
- `search` takes `attachments: true` (and `GET /api/v1/search?attachments=true`): it also searches the captured text of text attachments and returns them in `SearchResult.attachments` (`catalog`, `catalog_label`, `path`, `concept`, `snippet`), apart from the concept `hits`. The field is left out of the output when empty.
- `store::attachment_search::search`: one full-text query per catalog (`websearch_to_tsquery('simple', ..)`) over `attachment_text`, ranked by `ts_rank` then path, capped by `limit`.
- Tests in `src/mcp/attachment_search_tests.rs`: findability, ranking and the cap, deleted/purged/re-uploaded attachments, staged attachments with and without their changeset, another changeset's uploads, another catalog, an unreachable store, and the query plan using the GIN index.

## Changed
- The `search` tool description and `docs/reference/tools.md` mention the flag.
- `okf::search::cut` is `pub(crate)`, so attachment snippets are cut like concept snippets.
- The plan's Task 12 has a dated correction note.

## Notes
- Text rows exist from upload, before publish. A hit is only ever reached through a live manifest in the caller's view (published, or the pinned changeset's staged entry), whose incarnation matches the blob's, so unpublished uploads, tombstones, purged blobs and other catalogs' text are never returned. Access is the concept search's: the same selection, admission and unavailable-store handling.
- No migration: the manifest's digest is read by regex from documents of kind `attachment` in the one catalog; the GIN index narrows the text rows first. A digest column on `documents` would remove that scan if a catalog ever holds very many attachments.
- The attachment query is `websearch_to_tsquery('simple', ..)`, so it differs from concept search's all-terms substring match: whole words only (case-insensitive, no stemming), all required unless joined with `or`, `-word` excludes, and `"a phrase"` needs the words in order. The parameter, the result field, the tool description and the reference say so.
