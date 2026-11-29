# Issue #933: assert a restarted TestRedis cluster still owns all slots

## Cause

`TestRedis::start_again` on a cluster re-applied the announce settings and
waited for `cluster_state:ok`, but relied on `nodes.conf` surviving the restart
for the slots. A node that came back without its slots could still answer
`PING`, and the restart test checked nothing more, so a later test using keys
would have failed confusingly.

## Change

- `tests/support/redis.rs`: `wait_for_cluster` returns the `CLUSTER INFO` text
  it saw at `cluster_state:ok`; `start_again` passes it to the new
  `assert_owns_all_slots`, which panics unless `cluster_slots_assigned:16384`
  is present and quotes the slot and state lines it saw. Every caller that
  restarts a cluster is covered. No new wait: the existing 30 s bounded wait is
  reused, and the check is a single read of that final reply.
- `tests/multi_replica.rs`: the restart test (cluster case) now runs a keyed
  `SET`/`GET` through the handle built before the restart.

## Checks

Mutation: `CONFIG SET cluster-require-full-coverage no` and `CLUSTER DELSLOTSRANGE
0 99` before the wait make the cluster restart test fail with the new message
(`cluster_slots_assigned:16284`). Deleting every slot leaves `cluster_state:fail`,
so the existing 30 s wait times out first instead.
