# Observer span isolation is stated and tested

## Added

- A test that two `Observer`s live on two threads, and a third thread with no Observer, emit the same span name without any Observer seeing another's spans.

## Changed

- The `Observer` doc comment states the isolation guarantee (exporters owned per Observer, default of one thread only) and that a multi-thread runtime would break it.

## Notes

- No production code and no other test changed. Tests that assert exact counts on shared span names ("record", "GET /healthz") are safe by this guarantee.
- Candidate follow-up: assert the current-thread runtime flavor in `Observer::start`; today every call site complies.
