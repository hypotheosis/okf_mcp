# Issue #1164: the parallel-call NotFound hint covers every write tool, and only document paths

## Changed
- `move_concept`, `split_concept`, `delete_concept` (`src/mcp/restructure.rs`) and `revert`
  (`src/mcp/changesets.rs`) reply through `reply_write`, so a missing document path from them
  says to retry once a parallel call that creates it returns.
- `OkfError::RevisionNotFound { path, revision }` (`src/error.rs`) replaces the `NotFound` that
  `revert` built for a revision a path never had. It still answers as kind `NotFound`, status
  404, with the same message and `path` text, but the hint is added to `OkfError::NotFound`
  only, so it never reaches a revision. `NotFound`'s doc comment now says its subject is a
  document path for catalog document operations and the write tools, and names the other
  subjects the variant has outside them.

## Unchanged
- A missing or foreign changeset handle is `UnknownChangeset` (never `NotFound`), so it never
  had the hint; tests now pin that on an old tool and a newly covered one.

## Tests
- `tests/restructure.rs`: the hint on a missing path for the three restructuring tools; no hint
  for a missing revision (`revert`) or an unknown changeset (`delete_concept`, `edit_document`).
- Unit tests in `src/mcp/mod.rs` and `src/error.rs`.

## Review round 1
- `NotFound`'s doc comment no longer says its subject is always a document path: it says that
  holds for catalog document operations and the write tools, and names the other subjects the
  variant carries outside them.
- A store with no registry row (`src/stores/registry.rs`) could reach a write tool through
  `store_db`, and used to be a `NotFound` with the path `store`. It is now
  `OkfError::StoreNotFound` (same kind `NotFound`, 404, message and `path`), so it gets no hint;
  `housekeeping::open_store` matches the new variant.
