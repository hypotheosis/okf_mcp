# M23 Task 7: write-path rules for attachment paths (issue #1375)

## Added
- `AttachmentAuthority` (`None`, `Attachment`, `HistoryRevert`) and `OpOutcome::attachment_authority`.
- `write::apply_staged`, `Staged<T>`, `StoreHook<T>` and `OpFn`: a hook runs on the write's store transaction after the catalog and changeset locks and before the op is computed or any entry is upserted; its value reaches the op builder. `apply_audited` is now `apply_staged` with no hook.
- In a ready catalog (`attachments_ready_at` set, read fresh under `catalog_state ... FOR KEY SHARE` by `changesets::lock_catalog_ready`): ordinary ops are refused any touched path in a `.files` tree; attachment paths must be direct children with their owning concept present; a concept cannot be removed while its `.files` folder holds files; `revert` restores an attachment path only from a revision the attachment tools wrote (`revisions.attachment_manifest`), byte for byte.
- `delete_concept` and `move_concept` carry the concept's `<stem>.files/` paths (ready catalogs only).
- `attachments::readiness::try_mark_ready` and `Readiness`.
- `Workspace::attachments_ready`, `MemWorkspace::{with_attachments_ready, has_files_under, files_under}`, `paths::{in_files_tree, files_directory}`.
- `Stores::with_attachments_enabled`: a catalog created while `[attachments] enabled` is ready from its first revision.
- `history::has_manifest_revision`, `changesets::{attachments_ready, lock_catalog_ready, mark_manifest_entry}`.
- `tests/support/attachments.rs` (`seed_manifest`, `drop_blob`), shared with the library tests, and `src/write_attachment_tests.rs`.

## Changed
- `new_concept_path` refuses a `.files` path, in a ready catalog only.
- `upsert_entry` resets the entry's `attachment_manifest` flag; `apply` sets it for attachment writes.
- `history::RevisionContent` carries `attachment_manifest`.
- Starter files use `Derived::of_path`.
- The plan's Task 7 section records the divergences (readiness through `Workspace`, `StoreHook` over `StoreTx`, the flag not on `EntryRow`).

## Review round 1 (PR #1480)
- `try_mark_ready` ignores open changeset entries that only delete a path; the published document still blocks.
- `move_concept` and `delete_concept` grant `Attachment` authority only when the concept has attachments.
- The refusal for a `.files` path no longer names tools (they ship in Task 8), so it cannot drift from them.

## Notes
- A catalog that is not ready behaves exactly as before: every new rule is behind the readiness flag.
- Publish (Task 9) must copy `changeset_entries.attachment_manifest` onto the revision it writes and switch to `Derived::of_path`; import (Task 13) must switch too.
- `try_mark_ready` does not check the configuration; Task 8 and Task 9 call it.
