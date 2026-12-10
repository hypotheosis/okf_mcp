# Issue #1418: record the cold first page at one million catalogs

CLM-1548 (issue #732, concurrent bounded snapshot loads on a listing page) lacked a measurement of its goal: a cold first page under 50 ms at 1,000,000 catalogs.

- `tests/scale.rs` prints the measured cold first page next to `COLD_PAGE_BOUND`, so a gate log alone shows the margin.
- The module doc and the M18 plan note named `--test scale`; the test lives in the `it` binary, so the command is `gate.sh narrow --release --test it scale:: -- --ignored --nocapture`.
- Measured once, alone, in a release build (gate.sh narrow, 2026-12-10): seeding 1,000,000 catalogs, users, keys and documents took 65.0 s; `App::load` 1.20 ms; the cold first page (100 catalogs) 27.84 ms against `COLD_PAGE_BOUND` 50 ms; the repeat 2.88 ms; `limit=10` 1.16 ms. No loader change was needed.
- CLM-1548 re-audited: supported (EVD-7684 to EVD-7687).
