# Issue 1200: store transactions and acquired connections classify a lost store

`CatalogDb::begin` and `begin_with` now return a `StoreTx`, and
`CatalogDb::acquire` a `StoreConn` (`src/stores/tx.rs`). Both wrap the driver
value and implement `sqlx::Executor` for `&mut Self`, rewriting a driver error
that means "the store cannot be reached" the way `StoreExecutor` does (issue
#995). A statement, a commit and a rollback on a lost store now come back as
`OkfError::StoreUnavailable` (HTTP 503) instead of `Database` (500).

- The wrappers have no `Deref` to the raw transaction or connection, so a
  statement cannot skip the mapping. A store-layer function that took
  `&mut PgConnection` is now generic over `C` where `&mut C` is an executor:
  it accepts a `StoreTx`, a `StoreConn` or a raw connection (the account
  database's transactions and the tests' pools).
- Callers that passed `&mut tx` of an account transaction as a connection now
  pass `&mut *tx`: a generic parameter does not deref-coerce.
- Dropped the `.map_err(|error| db.classify(error))` after store commits and
  the `classify_store_failure` wrap in `evidence::read`.
- Kept the wrap in `CatalogCache::within_store_bound`: it also covers opening
  the store, whose schema migration runs on a raw pool connection.
- Still raw: `CatalogDb::pool()`, used by the registry for opening a store,
  its migration and the add-a-store ownership check.
- Tests: `src/mcp/unavailable_tests.rs` stops a proxy while a write tool, the
  discard route and `evidence::read` wait on a lock, and on a transaction's
  commit and an acquired connection; `src/stores/tx.rs` checks a live store's
  errors are unchanged.
- `docs/operations.md` names the remaining exception.
