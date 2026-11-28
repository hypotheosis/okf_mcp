# Issue 1037: wait for the follower to join, not a fixed 200 ms

## Added
- `Bounded::sharing_callers_for_test` (test builds only): counts the callers
  that have reached the single-flight point of a load, the leader and every
  caller that joins it.

## Changed
- `a_reader_that_joins_an_overtaken_read_does_not_remember_its_absence` waits
  (bounded by 30 s) until the cache has seen a second caller on the key,
  instead of sleeping 200 ms. Under load the follower could miss the 200 ms
  and read the database itself, failing the assertion.
- No production behaviour changed: the counter exists only under
  `#[cfg(test)]`.

## Notes
- The counter moves just before the cache's own join. A follower preempted
  in that instant could still arrive after the leader is released; the window
  is a few instructions, against 200 ms before.
- The other sleeps in `src/cache/` wait for a TTL or idle expiry on moka's
  real clock, or hold a loader open inside one `join!`; none waits for a task
  to join.
