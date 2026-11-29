# Issue #1052: journeys for replacing a selected catalog that stopped being readable

`refreshIdentity` (`src/http/ui/js/core/shell.js`) replaces a selected catalog
that is no longer readable with the identity's default catalog, or with the
first readable one. No journey drove that branch while another readable
catalog remained.

## Added

- `tests/ui_e2e/unlocks.rs`: two journeys. `staff` (an admin whose own team
  owns `alpha` and `bravo`) unlocks `main`, selects it, and ends the unlock.
  One uses a key whose default is `bravo` (not the first readable catalog);
  the other a key whose default is `main` (no longer readable), so the
  selection falls to `alpha`. Each asserts `#catalog-select` holds the
  expected catalog and that Browse shows that catalog (its slug under the
  page title and in every tree link), and that while Browse loaded no lock
  notice (`#browse-locked`) was ever inserted and no "needs an unlock" toast
  was raised. A MutationObserver installed before Browse loads records both;
  it is kept on `window` and any earlier one is disconnected first, so a
  second call on one page never records an entry twice.

## Changed

- Nothing in `src/`.

## Notes

- Five temporary mutation checks, each reverted (the PR's `src/` diff is empty):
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
     after the Browse poll passed. Check 3 was re-run with the reworked
     observer and still fails at the toast assertion.
- The mutation edits were not kept; their evidence is the run logs only.
- Every wait is on a real signal (`poll_eval`, `wait_text`), not a sleep, to
  stay clear of the boot race tracked in #1237.
