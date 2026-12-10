# Issue #1418: record the cold first page at one million catalogs

CLM-1548 (issue #732, concurrent bounded snapshot loads on a listing page) lacked a measurement of its goal: a cold first page under 50 ms at 1,000,000 catalogs.

- `tests/scale.rs` prints the measured cold first page next to `COLD_PAGE_BOUND`, so a gate log alone shows the margin.
- The module doc and the M18 plan note named `--test scale`; the test lives in the `it` binary, so the command is `gate.sh narrow --release --test it scale:: -- --ignored --nocapture`.
- Measured numbers and the gate record are in the PR's Validation section.
