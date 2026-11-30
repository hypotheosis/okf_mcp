# Issue 1275: capped exponential backoff for the test Postgres start

Under the full gate's load, `start_with_retry` (tests/support/pg.rs) used up
all four attempts on Docker's "driver failed programming external
connectivity" 500, and the tls `verify_full_*` tests panicked. The old pauses
(0.5, 1 and 1.5 s, 3 s in all) were shorter than the burst.

## Fixed host ports

None are involved. The tls tests and every Postgres start publish an
ephemeral port (`get_host_port_ipv4`). Only tests/support/redis.rs pins a host
port (`start_pinned`, via `free_port`), and no tls test starts Redis.

## Change

- `retry_pause` (pure) gives the pause after failed attempt n: 1, 2, 4, 8, 8 s
  (doubling, capped at 8 s) plus up to a quarter of it as jitter from a seed
  (pid, clock, attempt); `None` after the sixth attempt or when the pauses
  would pass 30 s in all.
- `START_ATTEMPTS` is 6. The retry log line is unchanged.
- `TRANSIENT_START_TEXTS` gains "failed programming external connectivity",
  the daemon's actual wording; the old "failed to program ..." never matched
  it. (The logged failures were retried because the elided tail of the error
  carried another known text.)
- No nextest test group: the pressure is daemon-wide (every test binary
  starts containers), so limiting only the tls tests would not lower it, and
  a group would serialise the tls tests.

## Evidence and limits

`retry_pause` is unit-tested (values, cap, jitter bound, attempt limit,
budget) without Docker. A longer backoff cannot be shown locally to fix the
load flake; this change is not reproduced under load.
