# Issue #1052: journeys for replacing a selected catalog that stopped being readable

`refreshIdentity` (`src/http/ui/js/core/shell.js`) replaces a selected catalog
that is no longer readable with the identity's default catalog, or with the
first readable one. No journey drove that branch while another readable
catalog remained.

## Added

- `tests/ui_e2e/unlocks.rs`: two journeys. `staff` (an admin whose own team
  owns `alpha` and `bravo`) selects one readable catalog, unlocks `main`,
  selects it, and ends the unlock. One uses a key whose default is `bravo`
  and selects `alpha` first, so `bravo` is neither the first readable catalog
  nor the previous selection. The other uses a key whose default is `main`
  (no longer readable) and selects `bravo` first, so the selection must fall
  to `alpha`, the first readable, not back to `bravo`. Each asserts
  `#catalog-select` holds the expected catalog and that Browse shows that
  catalog (its slug under the page title and in every tree link), and that
  while Browse loaded no lock notice (`#browse-locked`) was ever inserted
  and no "needs an unlock" toast was raised. `staff_key` takes the key's
  name, so two keys on one server never share one.
- `tests/ui_e2e/harness.rs`: `Ui::watch_page_load(selectors)` and
  `Ui::page_load_record()`, a watch for what a page load must not show. A
  MutationObserver installed before the navigation records every toast and
  each given selector an added element is or contains, so a toast or notice
  drawn and removed again is still seen. It is kept on `window`, and an
  earlier one is disconnected first, so watching twice on one page never
  records an entry twice. `PageLoadRecord` holds what it saw, with a unit
  test of how it is read.

## Changed

- Nothing in `src/`.

## Notes

- Six temporary mutation checks, each reverted (the PR's `src/` diff is
  empty), all run against the final test code. Each edit's diff is kept
  beside its run log in the worktree (`target/i1052-logs/r5-mut<N>.diff`):
  1. Forcing the replacement condition in `shell.js` false: both journeys time
     out on `#catalog-select`.
  2. Ignoring the default (always the first readable): only the default
     journey fails.
  3. Making Browse also read the locked `main` (raising an UnlockRequired
     toast while the tree still draws): both fail at the recorded-toast
     assertion. This is the only evidence that the toast log catches anything.
  4. Making Browse open the other readable catalog: both time out on the poll
     that ties Browse to the expected catalog.
  5. Making Browse draw the lock notice for 50 ms before it reads the tree:
     both fail at the assertion that `#browse-locked` was never inserted,
     after the Browse poll passed.
  6. Making the replacement put back the catalog selected before `main`:
     both journeys time out on `#catalog-select`.
- Every wait is on a real signal (`poll_eval`, `wait_text`), not a sleep, to
  stay clear of the boot race tracked in #1237.
