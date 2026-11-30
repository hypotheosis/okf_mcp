# OTLP Signal and FailureReason lists come from closed_set! (#1256)

## Added
- Nothing new in behaviour.

## Changed
- `Signal` and `FailureReason` in `src/telemetry/otlp.rs` are now declared
  with the `closed_set!` macro (imported from `telemetry::metrics`, where it was
  already `pub(crate)`). Their hand-written `ALL` arrays are gone; the macro
  generates `ALL` (same variants, same order) and an exhaustive `match`.

## Notes
- A variant added to either enum but left out of its `closed_set!` list now
  fails to compile with E0004 (non-exhaustive patterns), instead of being
  silently missing from `ALL`. Dropping `Metrics` from `Signal` or `Other` from
  `FailureReason` was tried by hand and produced that error.
- Other hand-written `ALL` arrays remain (for example in `src/okf/search.rs`,
  settings and unlocks); they are out of scope here.
