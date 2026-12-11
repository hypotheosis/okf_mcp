# Issue #1526: the test Observer refuses a multi-thread runtime

## Changed

- `Observer::start` (the test helper in `src/telemetry/subscriber.rs`) now panics when it is
  called inside a tokio runtime that is not current-thread. The subscriber is only the starting
  thread's default, so spans emitted on a multi-thread runtime's worker threads were missed and
  exact-count assertions could pass or fail by chance. The check is
  `runtime_flavor() == CurrentThread` rather than a match on `MultiThread`, because
  `RuntimeFlavor` is `#[non_exhaustive]` and any other flavor is equally unsafe. A plain
  `#[test]` (no runtime) and a current-thread runtime are accepted.
- `observe` is deliberately exempt: it calls a private `Observer::start_unchecked`. Its body is
  synchronous, so it runs wholly on the calling thread, including inside
  `tokio::task::block_in_place` on a multi-thread runtime, which four existing tests use.

## Tests

- A multi-thread runtime panics; no runtime and a current-thread runtime work; `observe` works
  under `block_in_place` on a multi-thread runtime.
