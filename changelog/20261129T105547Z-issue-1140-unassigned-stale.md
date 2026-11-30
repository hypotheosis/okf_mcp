# Issue #1140: the Unassigned view reloads through the mounted page

## Changed
- `renderUnassigned` (`src/http/ui/js/pages/users.js`) registers its `draw` as
  the module's `mounted` page, and an assignment reloads through
  `reloadMounted()` instead of `if (main.isConnected) await draw()`. An
  assignment that settles after the person left the view and came back now
  refreshes the view shown; one that settles on another page draws nothing
  (`reloadMounted` checks `mounted.main.isConnected`). Same approach as #1085
  and #1086.

## Added
- ui_e2e journey `an_assignment_that_finishes_after_navigating_away_updates_the_unassigned_list_shown`
  (`tests/ui_e2e/users.rs`): hold the key assignment PUT, go to Teams and
  back, release it, expect the key gone from the list. It fails (timeout on
  `#unassigned-empty`) with the fix reverted.

## Notes
- No node test: the console pages have no node unit tests (`tests/read_worker/`
  covers the reader), so the journey is the test.
- JS only, no Rust under `src/` changed, so `build-release` was not run.
