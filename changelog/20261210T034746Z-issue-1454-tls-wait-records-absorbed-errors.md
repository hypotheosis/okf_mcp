# Issue 1454: the tls readiness wait records the errors it absorbs

CLM-3080 ("the cause of the verify_full_* flake is identified") could not be
supported: the cause in #1213 was inferred from the code, and no failing log was
ever kept. This change does not find the cause. It makes the cause observable
the next time the flake happens.

- `tests/tls.rs`: the readiness wait (`wait_until_accepting_tls`) now returns the
  error of every probe it absorbed before one succeeded, through the new
  `wait_until_probe_succeeds` (the probe is a closure, so the wait is unit
  tested without Docker). When any probe failed first, one stderr line lists
  the errors. A first-probe success prints nothing. The timeout message is
  unchanged.
- `.config/nextest.toml`: an override keeps the output of the passing
  `verify_full_*` tests (`success-output = "immediate"`; `"final"` would be
  hidden by the profile's `final-status-level = "fail"`), so that line reaches
  the log `gate.sh` saves. A test that absorbed nothing prints no stderr line;
  the override does add libtest's short "running 1 test" block for these two
  tests. Checked with a temporary passing test that printed a marker: nextest
  showed it in the run output. The filter is `test(/verify_full_/)`: the test
  name nextest matches starts with the module (`tls::`), so an anchored `^`
  matched nothing (`cargo nextest list` showed it).
- Two unit tests cover the returned errors, the stderr line and the timeout
  message.
- `gate.sh` is unchanged: it already saves the full nextest output, including a
  failed first try, in `target/gate-records/`. Those logs are deleted with the
  worktree (#1538, out of scope here).
- No load reproduction was attempted (the owner forbids stress runs on the
  desktop for reproducing flakes).
- Ledger: CLM-3080 is retired and replaced by a claim that the wait records
  absorbed errors and the saved log shows them. A future occurrence needs its
  own issue.
