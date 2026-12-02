# M23 task 13: export and import with real bytes (issue #1381)

## Added

- `src/attachments/import.rs`: the attachment half of an import. `classify`
  validates every `.files/` path in an archive (`AttachmentPath::parse` after
  stripping `.purged.json`), the tombstone shape, a file next to its own
  tombstone, and orphans (an attachment whose `<dir>.md` is in neither the
  archive nor the catalog); all problems are listed in one refusal. `prepare_all`
  runs `ingest::prepare` per file (`Source::File`, no changeset), checks the
  quota early, and discards temporary copies on failure. `AttachmentImport::commit`
  runs inside the import transaction: it reads readiness under `catalog_state`
  `FOR KEY SHARE` (a change since the plan is a `Refused`, "run it again"), takes
  the digest locks sorted (P6), re-checks the quota, then `ingest::finalize`
  with `published_at: Some(now)`. `import_archive` is the entry point; after the
  commit it calls `cleanup_tmp`.
- `src/archive.rs`: `read_tarball_spooled` / `SpooledArchive` (documents in
  memory, each `.files/` entry spooled to an anonymous temporary file, still
  counted toward the cap), `ExportFile` / `ExportContent` (bytes or a reader of a
  known length) and the size-verifying `Exact` reader. `write_tarball` takes
  `impl IntoIterator<Item = ExportFile>`.
- `src/store/export.rs`: `export_with(.., Option<&Buckets>)`. In a ready catalog the
  archive carries each live attachment's bytes (read lazily over `SyncIoBridge`,
  one blob open at a time) and each purged attachment's tombstone as
  `<name>.purged.json`. `export` is `export_with(.., None)`.
- `src/http/archives.rs`: `spool_body` streams the upload to an anonymous file
  (`import_spool_dir`, default the system temporary directory) and answers 413
  `PayloadTooLarge` once more than `body_limit` bytes are read.
- `import_spool_dir` setting (docs/operations.md).
- `store::export::export_spooled`: `export_with` into an anonymous temporary
  file, rewound, with its length; the HTTP route and the command line share it.
- `archive::read_directory_spooled`: a directory import copies `.files/`
  files to temporary files as a tarball import does (issue #1494), so a
  directory carries attachment bytes; the CLI uses it.
- Tests (counts below): `src/attachments/import_tests.rs` (26), eight in
  `src/archive.rs` (one a hegel property: spooling then collecting equals
  `read_tarball`, execute bit included), two in `src/http/archives.rs`.

## Changed

- `store::import::import` is `import_with(.., &mut AttachmentImport.., )`: documents
  take `Derived::of_path(path, doc, ready)` with readiness read in the
  transaction; manifests are written as `attachment_manifest` revisions and
  counted in added/updated/unchanged; the missing-delete set leaves manifests
  alone. `ImportOptions` is unchanged.
- The import route no longer uses `DefaultBodyLimit` (the body goes to disk, so
  the cap is enforced while streaming) and the CLI imports and exports bytes when
  `[attachments]` is enabled.
- The 413 body is JSON (`PayloadTooLarge`); README and operations docs updated.
- The attachments plan: four `Corrected (issue #1381)` notes in Task 13 and a
  test-list note.

## Notes

- Behaviour is unchanged when `[attachments]` is absent or disabled (an
  archive's `.files/` entries then import as ordinary documents, as before) and
  for a machinery-scope import (attachments are dropped). With attachments
  enabled, an archive that carries `.files/` entries first runs the readiness
  transition (`ingest::ensure_ready`) on a not-ready catalog, which converts
  it or refuses with the transition's own message.
- The HTTP export writes the tarball to an anonymous temporary file in
  `import_spool_dir` and streams the response from it (with a
  `Content-Length`); the command line export writes the same temporary file
  and copies it to the output, so neither holds an export in memory.
- Review round 1 fixes: `SpooledFile` keeps the tar execute bit, so
  `read_tarball_spooled(..).into_files()` equals `read_tarball`; a machinery
  import drops every `.files/` entry of the archive, tombstones included, so
  none can overwrite a live manifest; a machinery import of an archive with
  no attachment no longer counts the catalog's retained manifests as incoming
  writes (`AttachmentImport::incoming_in_tree`), so `import --replace
  --only-machinery` works in a catalog that holds attachments.
- Review round 2: `import_spool_dir` needs about twice `max_import_bytes` of disk per
  concurrent import (the compressed body stays open while attachments spool),
  corrected in docs/operations.md and `Config::import_spool_dir`; two
  deterministic tests isolate the in-transaction quota and orphan re-checks
  (each fails without its check); a CLI test imports a directory holding a
  concept and its attachment and checks the export holds the bytes.
- Review round 3: the import's lint report now sees the imported attachments'
  manifests (they are in the analysis workspace, not written as documents), so
  a link to an imported attachment is not a `broken-link`
  (`a_link_to_an_imported_attachment_is_not_reported_broken`). The export
  bounded-memory regression test of the plan is tracked in issue #1497.
- A failure inside the transaction leaves the promoted objects to the sweep
  (P4: intents inventory them), and nothing is written to the catalog.
- Gates on the final head: fmt, lint, dylint, mcpjam, build-release green;
  test 4498 of 4498 passed (20 skipped) in each of the two `OKF_TEST_STORE`
  modes, no flaky retries; the JS suite 143 of 143.
