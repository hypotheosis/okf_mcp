# Issue #385: the users and my-keys drawers number their redraw as the write settles

## Cause

A write's redraw took its read number only when the redraw started, after the
list refresh was awaited. Two writes in one drawer whose first list read
answered late therefore redrew in the wrong order: the older write took the
newest number and drew its answer over the newer one (the Teams drawer was
fixed the same way in PR #384).

- Users (`src/http/ui/js/pages/users.js`): `changed` awaited the identity and
  list reads, then `openDetail` took `++reads`. A refusal from a newer write
  was wiped by the older write's late redraw.
- My keys (`src/http/ui/js/pages/my-keys.js`): Rename awaited `reload()` and
  redrew with `showKey` with no sequence check at all, so an older rename drew
  its older name over a newer one.

## Fixed

- Users: `changed` takes its number from `reads` (`settle`) as the write
  settles, before any other await, and passes it to `openDetail` as `read`.
  The display-name save takes it before the identity refresh. `openDetail`
  drops a redraw that a newer number has already overtaken. It does this
  before it sets `shown`, so the overtaken redraw cannot claim the drawer.
  Delete's refusal path already started its redraw before any await and needs
  no change.
- My keys: `showKey` keeps a per-drawer rename counter (shared by its
  redraws), taken as the rename settles and checked after the list reload, so
  an older rename never redraws over a newer one. Revoke redraws nothing (it
  closes the drawer), so it needs no number.

## Tests

- `ui_e2e::users::an_older_writes_late_list_read_never_redraws_over_a_newer_refusal`
- `ui_e2e::self_service::an_older_renames_late_list_read_never_redraws_over_a_newer_rename`

Each was shown red with its fix reverted.
