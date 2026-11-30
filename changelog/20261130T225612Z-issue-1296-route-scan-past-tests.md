# Issue #1296: the open-route scan reads code after a test module

Date: see the file name (UTC).

## Added

- `mask_non_code` in `src/http/open_routes_tests.rs`: a same-length copy of a
  source file with comments, strings (raw ones included) and char literals
  blanked, so braces and attributes in them are ignored.
- Three tests: code after a test module is scanned; braces in strings, raw
  strings, chars, lifetimes and comments do not end a test item early; a
  `#[cfg(test)]` inside a string or comment cuts nothing.

## Changed

- `non_test_text` now cuts each plain `#[cfg(test)]` item (module, fn, impl by
  matching braces; `use` and `mod x;` to the `;`) instead of stopping at the
  first test module, so a production `.route(` placed after one is checked.
- The module doc and `docs/operations.md` no longer state the old limit.

## Notes

- Not handled: `#[cfg(all(test, ..))]` and other compound forms (none exist in
  `src/http` or `src/oauth`).
