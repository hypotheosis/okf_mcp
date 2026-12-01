# Issue #1047: the console routed one address twice

Most likely cause of the extra `/api/v1/search` request in
`an_empty_choice_is_kept_and_searches_nothing` and
`search_within_the_cap_names_no_catalogs_and_shows_no_chooser`:
`src/http/ui/js/core/router.js` called `route()` for every `hashchange` event,
even when a `route()` already running had read the new hash. A navigation made
while the console boots (the journeys' `ui.login` returns once the shell is
visible, then `ui.open` changes the hash) can order as: hash set, the boot's
`start()` calls `route()` and reads the new hash, then the queued `hashchange`
event arrives and routes it again. The page rendered twice and sent its
requests twice. The new journey reproduces that order by force; the two original journeys were not seen failing this way. The double render is real (not a counting artefact), so the
journeys' exact counts stay.

Fix: `route()` records the hash it routes, and the `hashchange` listener skips
an event whose own `newURL` hash is the one last routed. (The event's hash, not `location.hash`: after an away-and-back navigation made before the first event ran, `location.hash` is the final hash for both events, and the first must still route it. A first version compared `location.hash`, and the `recent` Load older journey, which opens `/browse` then `/recent` at once to pick up a changed page size, timed out in the full test-ui gate, and a `maintenance` Load older journey (which opens `/findings` then `/runs`) timed out once in the full test gate; the log does not show that the listener caused the second.) `go()` still re-routes a repeated
hash on purpose (it calls `route()` directly).

Test: `a_hash_already_routed_is_not_routed_again_by_its_hashchange` sets the
hash, routes it by hand and lets the event arrive while the render is in
flight, counting searches as they are sent. It sent 2 before the fix and 1
after.

`browse::the_suspended_view_names_the_catalog_and_its_team_by_label` is a
different cause, in the test. Run alone it failed once in six runs
(`OKF_TEST_STORE=same`, first run; the other five passed), at the one-shot
`assert!(shown.contains(...), "{shown}")`, and the panic message was empty:
`ui.text("#browse-suspended")` returned "". `ui.login` returns once the shell is
visible, the boot's own `route()` then renders the default Browse page (which
draws the suspended notice), and the journey's `ui.open("/browse/main")` is a
real second navigation that replaces that view with a new one showing
"Loading..." until its tree read answers. `wait_text` can match the first
view's notice, and the read that follows lands on the second view, where the
element is absent. The journey now waits for the team line with `wait_text`,
which polls until the final view shows it. That the empty read came from this
order is inferred from the empty message and the code, not shown by forcing the
order.
