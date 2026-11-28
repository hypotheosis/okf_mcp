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
  expected catalog and that Browse reads it with no lock notice.

## Changed

- Nothing in `src/`.

## Notes

- Proven by breaking `shell.js` temporarily: with the branch's condition
  forced false both journeys time out on the switcher; with the default
  ignored (always the first readable) only the default journey fails.
- Every wait is on a real signal (`poll_eval`, `wait_text`), not a sleep, to
  stay clear of the boot race tracked in #1237.
