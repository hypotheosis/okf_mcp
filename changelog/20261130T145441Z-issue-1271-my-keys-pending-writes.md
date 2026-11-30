# Issue 1271: My keys drawer Rename and Revoke are guarded by a pending-write key

## Cause

`showKey` in `src/http/ui/js/pages/my-keys.js` started Rename
(`api.patch`) and Revoke (`api.del`) directly. A double submit, or a submit in
a drawer closed and opened again while the write ran, sent a second request (a
second Revoke toasts a spurious 404). A refusal was only toasted; its reason
was not kept in the drawer.

## Changed

- `src/http/ui/js/pages/my-keys.js`: the Rename input and button are guarded
  with `mykey:<key id>:rename`, the Revoke button with `mykey:<key id>:revoke`
  (`core/pending.js`), and each write starts with `once`. The state lives in
  the module (only the PATCH or DELETE is guarded, not the list read after
  it, so #385's overlapping-rename ordering still applies), so a reopened drawer is drawn disabled until the write settles.
  A refused write redraws the drawer from the key as it was and shows the
  reason in `#my-key-rename-error` or `#my-key-revoke-error` (as the Teams
  drawer does, #1269); a refused rename keeps what was typed. The key id, not
  a prefix, names the key: it is what the request path uses and is unique.
- `tests/ui_e2e/self_service.rs`: three journeys. A held rename and a held
  revoke each run once across a double submit and a reopened drawer, and
  re-enable once settled (the revoke checks no 404 toast). A refused rename
  and a refused revoke show their reasons in the drawer.

## Known gap

A drawer reopened while a write runs still shows the key as it was when the
list row was drawn, so after a revoke settles its Revoke is enabled again and
would 404. Not changed here.
