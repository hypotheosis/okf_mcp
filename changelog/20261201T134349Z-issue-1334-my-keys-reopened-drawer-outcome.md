# Issue 1334: a My keys drawer reopened mid-write shows the write's outcome

## Cause

`showKey` in `src/http/ui/js/pages/my-keys.js` redrew only the drawer instance
that started a rename or revoke. A drawer closed and opened again while the
write ran is a new instance (a new `drawerTicket`), so it never learned the
outcome: after a held revoke settled it still offered an enabled Revoke (a
DELETE the server refuses with 409, already revoked), after a held rename it
kept the old name, and a refusal arriving after the reopen was only toasted. This is the known gap
recorded in the #1271 changelog entry.

## Added

- `shownKey` (module state): the key drawer shown last, with its key, ticket,
  page and reload, and `drawerOf(id)`, which returns it while its ticket is
  current and it shows that key.
- `keyRenames` (module state): the renames numbering per key id, shared by
  every drawer of that key, so an older rename's late list read still finds a
  newer rename or refusal across a close and reopen.

## Changed

- A settled rename redraws whichever drawer shows the key then with the
  renamed key; a refusal redraws it with the reason (and the typed name, for a
  rename); a settled revoke closes it, as it closed the drawer that started
  the write. No drawer shows the key: nothing is drawn (the toast stays).
- `showKey` no longer takes a `renames` argument; it looks the numbering up by
  key id.
- `tests/ui_e2e/self_service.rs`: the #1271 reopen journeys now check the
  outcome: the reopened drawer shows the new name after a held rename, and no
  longer shows Revoke after a held revoke. A new journey holds a rename the
  server refuses (a name with a space), closes and reopens the drawer, and
  checks the reason and the typed name show in the reopened drawer.

## Notes

- With the fix reverted, the three new checks fail (each times out waiting for
  the new name, the hidden Revoke and the refusal reason).
- A revoke closes the reopened drawer rather than redrawing it as revoked:
  that matches what the drawer that started the revoke already did, so the
  page behaves the same whether or not the drawer was reopened. Reopening the
  key from the reloaded list (with Show revoked and expired keys) draws it
  revoked, without Revoke.
- Review fix: a settled revoke also bumps the key's rename number and drops
  its cached renamed key. Before, a rename whose list read was still out when
  the key was revoked could, once that read answered, redraw the key's revoked
  drawer from the PATCH's active key, with Rename and Revoke offered again.
  `a_renames_late_list_read_never_redraws_a_revoked_key_as_active` holds that
  read across the revoke and checks the revoked drawer keeps no controls; it
  fails without the fix.
- Review fix, second ordering: a rename the server takes before the revoke
  can answer after the revoke settles, numbered after the bump. A per-key
  `revoked` flag, set by the revoke, keeps that answer's key out of the cache
  and off the drawer. `a_rename_answered_after_a_revoke_never_redraws_the_key_as_active`
  holds the PATCH's answer across the revoke; it fails with the bump alone.
- Review fix, round 2: the cached renamed key lived as long as the page's
  module, so a refusal could redraw it over a newer key (renamed elsewhere,
  then reopened from a fresh list). A rename now drops its snapshot once its
  list read has answered, unless a newer rename's replaced it; the cache only
  bridges a read still out. `a_refusal_after_a_rename_elsewhere_keeps_the_newer_name`
  fails without the fix.
