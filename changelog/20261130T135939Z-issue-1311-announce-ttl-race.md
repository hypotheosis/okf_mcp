# Issue 1311: `a_lost_announcement_is_caught_up_when_the_row_expires` raced its own TTL

## Cause

The test set `catalog_ttl` to 500 ms, had A publish, then read B and asserted
the read did not yet show the edit ("no announcement reached B"). B's cached
directory row expires by wall clock, so when the publish plus that read took
longer than 500 ms (a loaded machine), B's row had already expired and B
legitimately read the new state through the TTL backstop. The assertion failed
on both nextest tries, and its message was misleading: B had not received an
announcement, it had caught up early on its own.

Reproduced deterministically by putting a temporary 600 ms sleep between the
publish and the `before` read: the old test failed with `no announcement
reached B`.

## Changed

- `src/shared/announce/catalog_tests.rs`: the test now uses `never_expiring()`
  (a one-hour `catalog_ttl`, as its sibling `a_subscriber_catches_up_...`
  does), so `before` is always read from the cached row. Expiry is then made
  to happen with `CatalogDirectory::mark_all_stale`, which marks every cached
  row as loaded before the mark; the next use reads the row again, exactly
  what an aged row gets. Both assertions and the test's intent are unchanged:
  without an announcement, B sees the edit only once its row is read again.
  No production code changed.

## Notes

- `mark_all_stale` stands in for the clock: it exercises the re-read and
  snapshot refresh after expiry, not moka's own TTL timer. The TTL timer
  itself is covered by `a_change_no_message_described_is_read_after_the_ttls`
  in `src/app.rs`.
- Mutation check: with the `mark_all_stale` line removed (and the 600 ms
  injection in place) the test fails on `B caught up once its row expired`.
- Tests with a similar short TTL, checked only by name and constants, not
  changed here: `a_change_no_message_described_is_read_after_the_ttls`
  (`src/app.rs`, 200 ms, asserts "still cached" before sleeping) and tests
  with a 100 ms `credential_ttl` (`src/http/mod.rs`, `src/http/read.rs`).
  They are different tests with a different cache, not this one's pattern
  repeated; candidates for a follow-up.
- `until_read` is bounded by `WAIT` (10 s) and polls every 20 ms; that bound is
  not the cause.
