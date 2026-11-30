# Issue 1281: a timed-out cluster restart wait reports the last CLUSTER INFO

`TestRedis::start_again` on a cluster used to panic with only "the one-node cluster recovers
within 30 s: Elapsed", discarding what the wait had seen.

- `wait_for_cluster` and `connect_when_ready` now record what they last observed in a
  `LastSeen` the caller owns; the 30 s timeout is unchanged and the caller reads `LastSeen`
  after the timeout drops the wait.
- The timeout panics with `timeout_message`: the `cluster_state` and `cluster_slots_*` lines
  of the last `CLUSTER INFO`, or that none was read plus the last connection error.
- The line filter is shared with `assert_owns_all_slots` as `slot_state_lines`.
- Two Docker-free unit tests cover the message (fail-state sample; never-read cases).

Test support only (`tests/support/redis.rs`); no production code changed.
