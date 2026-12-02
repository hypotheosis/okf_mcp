# Issue 1512: captured text whose tsvector is too long no longer refuses the file

## Added
- `ingest::move_text`, the one place captured text enters `attachment_text` (ingest, `attach_inline` and import all reach it through `finalize`). It inserts under a savepoint; on SQLSTATE 54000 (`string is too long for tsvector`) it rolls back to the savepoint and retries with half as many characters, repeatedly (`left()`, so a cut never falls inside a UTF-8 sequence), down to 1,024 characters, then stores an empty text. No migration.
- Regressions: `text_whose_tsvector_is_too_long_is_staged_with_a_searchable_prefix` (ingest) and `imported_text_whose_tsvector_is_too_long_keeps_a_searchable_prefix` (import), using 116,000 distinct eight-letter words (about 1,044,000 bytes, under the default `text_capture_max`).

## Changed
- `get_attachment` with `inline: true` refuses a file whose stored text is shorter than the file (the captured text is the file's exact bytes, so a shorter one is a prefix), pointing at the download.
- `docs/operations.md` says search covers a prefix for such a file.

## Notes
- Option (b), a migration bounding the generated column, was not taken: no fixed prefix length is known to keep the vector under the cap, and altering a generated column rewrites the table.
- The savepoint keeps the staging or import transaction alive; the only cost is the retries, which only a rare file pays.
- The stored `text` is the search text, so the full text is not kept for such a file; it remains in the bucket.
