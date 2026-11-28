# Issue #1047: the console routed one address twice

Cause of the extra `/api/v1/search` request in
`an_empty_choice_is_kept_and_searches_nothing` and
`search_within_the_cap_names_no_catalogs_and_shows_no_chooser`:
`src/http/ui/js/core/router.js` called `route()` for every `hashchange` event,
even when a `route()` already running had read the new hash. A navigation made
while the console boots (the journeys' `ui.login` returns once the shell is
visible, then `ui.open` changes the hash) can order as: hash set, the boot's
`start()` calls `route()` and reads the new hash, then the queued `hashchange`
event arrives and routes it again. The page rendered twice and sent its
requests twice. It is a real double render, not a counting artefact, so the
journeys' exact counts stay.

Fix: `route()` records the hash it routes, and the `hashchange` listener skips
an event whose hash is the one last routed. `go()` still re-routes a repeated
hash on purpose (it calls `route()` directly).

Test: `a_hash_already_routed_is_not_routed_again_by_its_hashchange` sets the
hash, routes it by hand and lets the event arrive while the render is in
flight, counting searches as they are sent. It sent 2 before the fix and 1
after.

`browse::the_suspended_view_names_the_catalog_and_its_team_by_label` could not
be reproduced (six runs alone, three per store mode, all passed) and no cause
was found in the code; it is not claimed fixed. Its team line is now awaited
with `wait_text` instead of read once.
