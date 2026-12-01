# Issue 1303: tests for the paths that keep working with separate_stores off

## Added
- `cli::stores::tests::catalog_create_on_a_registered_store_works_with_the_setting_off`:
  `catalog create --store <registered store>` succeeds and places the
  catalog on that store with the setting off.
- `http::api::stores::tests::pin_and_unpin_of_a_registered_store_work_with_the_setting_off`:
  `PUT` and `DELETE /teams/{team}/store` on a registered separate store
  succeed with the setting off, and each writes one audit entry.
- `ui_e2e::stores::turning_separate_stores_on_in_settings_enables_the_add_form`:
  the console Settings page turns `separate_stores` on, and the Stores page
  then shows the Add fieldset enabled, with the no-credential scan run on it.

## Changed
- Nothing in production code.

## Notes
- Each test was shown to fail by routing its path through
  `settings::require_separate_stores` (the CLI and API tests) or by skipping
  the Save click (the UI test), then reverted.
