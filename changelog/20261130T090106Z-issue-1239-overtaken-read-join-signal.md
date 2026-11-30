# Issue 1239: the overtaken-read test waits for the join, not for the counter

Test-only change. Production behaviour is unchanged: the only edit outside
`#[cfg(test)]` is that `load_present_once` binds the `try_get_with` future to a
local before awaiting it (same arguments, same body, same await).

## What was wrong

`a_reader_that_joins_an_overtaken_read_does_not_remember_its_absence`
released leader A once a `#[cfg(test)]` counter in `Bounded` read 2. The
counter was incremented at the top of `load_present_once`, before moka's
`try_get_with` joins the in-flight load. A follower preempted in that gap
reached moka after A was released, did its own read and saw the seeded row,
so the assertion "B shared the old answer" failed.

## What changed

- `src/cache/bounded.rs`: the `sharing_callers` counter is replaced by
  `joined_followers`, behind `#[cfg(test)]`. `observe_join` wraps the
  `try_get_with` future and counts a caller the first time that future returns
  `Pending` while the caller's own init future has not started (the init
  future stores a flag as its first statement).
- `src/cache/directory.rs`: the test waits for `joined_followers_for_test() >= 1`.

The wrapper boxes the moka future before polling it. A first version that kept it
inside an `async fn` doubled the frame size and overflowed the stack of the HTTP
tests' threads in the debug build.

## Why the signal is exact

In moka 0.12.16 (`future/value_initializer.rs`, `try_init_or_read`) the only
await that can return `Pending` before the init future runs is
`existing_waiter.read().await`: the first cache read is ready provided no moka
operation on this cache was cancelled earlier (nothing in this test cancels
one; otherwise `retry_interrupted_ops` could wait), the caller's own fresh
waiter lock is ready (no contention), and the second cache read, after the
waiter is registered, does not record a read and cannot wait. The leader
holds its waiter's write lock from before it registers the waiter until it
publishes its result, and A parks inside its loader meanwhile. A caller that
returns `Pending` without having run its init future therefore holds A's
waiter and gets A's answer. The flag store and the poll that observes it are
in the same task, so program order makes the check exact.

## Evidence

Recorded in the pull request description (repeat runs, the injected-yield
demonstration of the old race and the mutation check).
