# Issue 1243: the rename test no longer races the settings reload

## What was wrong

`http::read::tests::the_served_files_follow_a_rename_made_at_run_time`
failed on its first try in a full run and passed on the retry.

The reader's page, manifest and `shell.json` take the product name from
`App::settings()`. Every request except `/healthz` first calls `App::fresh_settings()`
(`src/http/mod.rs`), which reloads the snapshot only when it is older than
`credential_ttl` (the test sets 100 ms). The test fetched the three paths one
after another, so the snapshot could expire between them: `/read/`, fetched
first, still carried the old name while the manifest, fetched next, carried
the new one. The poll loop left on the manifest alone, and the assertion on
`/read/` then failed. A second way to fail: the loop bounded the wait at
50 x 100 ms of wall-clock time, which a loaded machine could exceed.

I reproduced this with a 150 ms sleep injected after the first request of
each fetch round: the old test failed on the `/read/` assertion every time.
The injection is not committed.

## Changed

- The test calls `App::reload_settings()` right after `settings::set`, the
  way the server does on a `Settings` message and the way
  `housekeeping.rs` tests learn of a setting. The snapshot is then current
  and later expiries find `admin_generation` unchanged and keep it, so all
  three bodies carry the new name however the requests fall against the TTL.
- The poll loop is gone; the test fetches the three files once and keeps all
  three assertions.

## Notes

- With the same injected delay, the new test passes. With the
  `reload_settings` call removed and the delay in place, it fails on the
  `/read/` assertion.
- No other test in `src/http/read.rs` polls on one body and asserts on
  another.
