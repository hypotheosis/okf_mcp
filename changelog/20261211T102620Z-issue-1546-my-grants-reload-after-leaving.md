# My grants reloads its lists after a write settles on a page that was left (#1546)

Same bug #1474 fixed in My keys (#1543): a settled grant edit or revoke reloaded the
list only while the page that started it was on screen. A user who left My grants
mid-write and came back had a table read before the write, never reloaded.

## What changed

- `src/http/ui/js/pages/my-grants.js` keeps `livePage`, the My grants page rendered
  last (`main`, the grants reload and the consents reload). `reloadList(main, reload)`
  reloads through the starting page while it is on screen, else through `livePage`
  while that is on screen, else reads nothing. The grant edit and the grant revoke use it.
- Forget (the Remembered clients action, #1521) redraws both lists through `livePage`
  only while it is on screen. Before, it called module-level reloads that read the
  consents and the grants even when no My grants page was on screen. The module-level
  `reloadConsents`, `consentTable` and `shownReload` are gone.
  It looks at `livePage` again before each of its two reads, since the user can leave
  while the first is pending (PR #1574 review).
- ui_e2e journeys in `tests/ui_e2e/self_service.rs` hold each write with `Ui::hold_next`,
  leave and return (or leave for good), release, and check the table (or, for Forget,
  the page's resource timings).

## Limits

- Forget followed by leaving and returning already worked before this change (the
  module-level reloads pointed at the newest page), so that journey is a regression guard.
- The "reads nothing" journey looks at resource timings after a 1.5 s settle window; a
  read that starts later than that would go unseen.
