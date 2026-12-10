# My keys reloads its list after a write that outlived its page (issue #1474)

## Added
- ui_e2e journeys `a_rename_settling_after_leaving_and_returning_updates_the_table`,
  `a_revoke_settling_after_leaving_and_returning_updates_the_table` and
  `a_key_created_after_leaving_and_returning_appears_in_the_table`: each holds the
  write, leaves My keys and comes back, lets the write settle, and checks the new
  page's table.

## Changed
- `src/http/ui/js/pages/my-keys.js`: a rename, revoke or create that settles after
  the user left My keys and came back read the list only `if (main.isConnected)`,
  so the page they came back to (read before the write settled) kept its old rows
  while the drawer showed the outcome. They now call `reloadList`, which reads
  through the page that started the write while it is on screen, else through the
  My keys page rendered last (`livePage`).
- `livePage` rather than `drawerOf(key.id)?.reload`: the drawer route would reload
  only when a drawer is open on the returned page; a user who returns and does not
  reopen the drawer would still see a stale table.

## Notes
- The admin keys page (`keys.js`) has the sibling gap, issue #1475; not changed here.
