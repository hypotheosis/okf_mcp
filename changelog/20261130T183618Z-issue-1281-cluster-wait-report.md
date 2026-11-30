# Issue 1281: a timed-out cluster restart wait reports the last CLUSTER INFO

`TestRedis::start_again` on a cluster used to panic with only "the one-node cluster recovers
within 30 s: Elapsed", discarding what the wait had seen.

- `wait_for_cluster` and `connect_when_ready` now record what they last observed in a
  `LastSeen` the caller owns; the 30 s timeout is unchanged and the caller reads `LastSeen`
  after the timeout drops the wait.
- The timeout panics with `timeout_message`: the `cluster_state` and `cluster_slots_*` lines
  of the last `CLUSTER INFO`; or, when none was read, which of three states the wait was in:
  no connection tried, never connected (with the last connection error), or connected but no
  `CLUSTER INFO` yet (an earlier refusal is kept as history). `LastSeen` has a `connected` flag
  next to the last error for this (review of PR 1341).
- The line filter is shared with `assert_owns_all_slots` as `slot_state_lines`.
- Docker-free unit tests cover the message (fail-state sample; the three never-read states) and
  one drives `connect_when_ready` against a local listener that never serves `CLUSTER INFO`,
  so the connected-then-stalled state is exercised through the function that records it.

Test support only (`tests/support/redis.rs`); no production code changed.
