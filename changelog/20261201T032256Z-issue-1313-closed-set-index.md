# Issue 1313: closed_set! derives index() and COUNT; three more enums move onto it

## Added
- `closed_set!` now also generates `COUNT` (the length of `ALL`) and a
  `const fn index(self)` (a variant's position in `ALL`, which follows the
  list's order, not the enum's declaration order).
- A `compile_fail,E0004` doctest pins the missing-variant error, and unit
  tests check `ALL`, `COUNT` and `index()` for a set listed out of order and
  for the real sets.

## Changed
- The macro moved from `telemetry::metrics` to the crate root
  (`src/closed_set.rs`, `#[macro_export]`) so a doctest can reach it as
  `okf_mcp::closed_set!`; every user imports `crate::closed_set`.
- `Signal::index` and `FailureReason::index` are the generated ones, and
  `ExportFailures.counts` is sized by `Signal::COUNT` and
  `FailureReason::COUNT`.
- `MailStatus::slot` (a hand-written position) is deleted for the generated `index()`, and `MailQueueDepth.counts` is sized by `MailStatus::COUNT`.
- `search::Field`, `SettingKey` and `unlocks::Category` use `closed_set!`
  instead of hand-written `ALL` arrays; a variant missing from the list is
  now a compile error. Order is unchanged. `Field`'s private `COUNT: u8`
  became `TERM_TIER_OFFSET` so it does not clash with the generated `COUNT`.

## Notes
- `Field`'s explicit discriminants, derives and `SettingKey`/`Category`'s
  `#[value]`/serde attributes stay on the enums; the macro only adds an impl.
- The macro is now exported from the crate (`okf_mcp::closed_set!`) because a
  doctest can only use public items.
