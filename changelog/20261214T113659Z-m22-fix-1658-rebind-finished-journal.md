# M22 fix #1658: finished journals accept a rotated maintenance key

## Added

- `JournalStore::open` re-binds a finished journal to a rotated maintenance
  key. When the stored binding differs from the opening credential's only in
  the credential hash, and the journal is not unfinished by the loop's own
  definition (`loop_state::unfinished_journal`: terminal, or no run id and no
  pending mutation), the journal gets the new binding. It is validated under
  the old binding and the new one, written with the same atomic, private
  (0600) write as `save`, under the store's lock, and logged with no
  credential or hash.
- Tests in `src/investigator/journal.rs`: a terminal and a never-started
  journal re-bind and keep everything else; an unfinished run and a lost
  claim still refuse the new key and stay byte-for-byte unchanged; a changed
  origin, endpoint or catalog refuses, with or without a new key; the re-bind
  logs no hash.

## Changed

- `loop_state::unfinished_journal` is `pub(super)` so the journal store reuses
  it.
- `JournalStore::save` writes through a private `persist`, shared with the
  re-bind.
- `investigator_journal_rejects_corruption_and_rebinding` no longer expects a
  credential-only difference on its finished journal to refuse.

## Notes

- Matches the design spec (Recovery): rotating the key makes only catalogs
  with unfinished journals refuse. Found by the M22 claims audit (CLM-5189).
- The legacy `run-once` journal at the state root is opened through
  `JournalStore` too, so the same rule applies there; `run-loop`'s own check of
  it (refuse an unfinished one) is unchanged.
- The rotation procedure in the operator docs is rewritten by #1328.
