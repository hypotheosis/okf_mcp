# M23 Task 4: `AttachmentStore`, the memory fake and the filesystem backend

Issue #1372, part of epic #1368 (concept attachments).

## Added

- `src/attachments/store.rs`: the `AttachmentStore` trait (`put_stream`, `promote`,
  `head`, `get_stream`, `delete_all_versions`, `presign_get`, `sweep_tmp`),
  `BodyStream`, `TmpSweep`, `AttachmentError` (with `into_okf`), `ObjectKey`
  (`blob` and `tmp`, built only from the registry's catalog id, a digest and a
  uuid) and `BodyHasher`, which counts, hashes and caps a body for every backend.
- `MemoryStore` (`store/memory.rs`): a test fake that models object versions,
  returns `https://memory.example.com/<key>?sig=test` from `presign_get` and has a
  `fail_next(n)` outage switch. It is not behind `#[cfg(test)]`.
- `FilesystemStore` (`store/filesystem.rs`): every object, `promote` included, is
  written under `root/tmp/` and installed by an atomic `rename`, so a crash never
  leaves a partial content object. Construction refuses a root that is not a
  writable directory, a prefix that leaves the root, and a root whose `tmp/` is
  on another device.
- `attachment_store_conformance!` (`store/conformance.rs`): one test suite as a
  macro, instantiated here for both backends and ready for Task 5's S3 backend.
- `bytes` as a direct dependency.

## Changed

- The attachments plan: a dated correction under Task 4 for the shipped names and
  shapes (`MemoryStore::new(prefix)`, `FilesystemStore::new(root, prefix)`, the
  macro's form, `BodyHasher`), and for the dependency list.

## Notes

- Bounded memory: the filesystem backend reads and writes 64 KiB chunks and never
  holds a whole object. The memory fake holds whole objects, as a test fake may.
- `AttachmentError::Unavailable` is built from an I/O error's kind only, so a path
  never reaches a log line or a response.
- Nothing calls the store yet: the registry (Task 6) and the ingest pipeline
  (Task 8) do.
