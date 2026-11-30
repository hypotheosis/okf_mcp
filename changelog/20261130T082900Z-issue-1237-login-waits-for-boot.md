# `Ui::login` waits for the console's boot view (#1237)

`Ui::login` returned as soon as `#app` was visible. The console's boot
(`start()` then `route()`) may not have rendered its default view by then, so
a journey's next `ui.open` raced the boot render, and a `wait_text` could match
text of the boot view before the replacement view took its place.

## Changed
- Console JS, `core/router.js`: `mount` sets `data-rendered` on the new view
  once its render has settled (returned or thrown). A view still awaiting its
  API answers is the `#main .view` without it. Nothing in the console reads
  the attribute; it is a test-friendly signal (the pages share no loading
  marker; only some draw their own "Loading..." text).
- Test harness (`tests/ui_e2e/harness.rs`): new `Ui::wait_booted` waits for a
  `#main .view[data-rendered]`. `Ui::login` and `Ui::sign_in_password` call it
  after the shell shows, so both sign-in helpers share one wait. New
  `Ui::fill_login` (the first half of `login`) for a journey that must act
  between the submit and the boot's first view.

## Tests (tests/ui_e2e/login.rs)
- `login_returns_only_after_the_boots_first_view_has_rendered`: delays the
  boot's `/tree` read by a second (a fetch wrapper installed at document
  start), then asserts, with no polling, that the view is settled the moment
  `login` returns.
- `a_route_opened_while_the_boot_view_is_in_flight_is_the_one_left_on_screen`:
  holds the boot's `/tree` read with `hold_next`, waits until it is held (the
  boot view exists without `data-rendered` and shows "Loading..."), opens
  `/keys`, releases the held read, and asserts exactly one view remains, the
  Keys one, with no browse tree.

## Mutation check (run locally)
- Without the `wait_booted` call in `login`, the first journey fails (2 of 2
  runs): "login returned while the boot's view was still loading". The second
  journey does not use `login`, so it passes without it.
- With `mount` appending instead of replacing the view, the second journey
  and the existing router journey fail, as does the first.

## Not changed
Journeys that poll as a workaround for this race (for example those that
`wait_text` right after `login` and `open`) were left alone; they can be
simplified separately.
