# Issue #1466: the codes-table pagination test is shown to fail under mutation

Claim CLM-3647 says the journey `ui_e2e::keys::the_codes_table_shows_codes_past_the_first_page`
fails when the `keys.js` loop is reduced to a single request. The audit could not
decide it because nobody had recorded that run. No product or test code changes.

## What was run

Both on head `676a6f5b8e0a` (main after PR #1540), each under one shared Postgres
(`scripts/test-pg.sh run`, as the `test-ui` recipe does), with a Docker daemon and
Chromium available. `gate.sh test-ui` takes no filter, so the narrow gate was used:

1. Mutated: `tools/agentic/gate-check.sh mutate --patch <patch> narrow --test it
   ui_e2e::keys::the_codes_table_shows_codes_past_the_first_page`. The patch changes
   `} while (after !== null);` at `src/http/ui/js/pages/keys.js:446` to
   `} while (false);`, so the console reads one page only.
   - Record `target/gate-records/676a6f5b8e0a.jsonl`, kind `mutation`: exit 101,
     outcome `failed_as_expected`, tree restored.
   - Its gate record (log `676a6f5b8e0a-narrow-T8m1Ny.log`): `cargo test`, 1 run,
     0 passed, 1 failed, `test result: FAILED. 0 passed; 1 failed`, panic
     `timed out waiting for [data-test=code-bulk-100]`. A test failed, so this is
     not a build or usage error.
2. Unmutated: `tools/agentic/gate.sh narrow --test it <same filter>`: exit 0, 1 run,
   1 passed, 0 failed (log `676a6f5b8e0a-narrow-ZITOrB.log`).

## Result

The test fails exactly when the second page is not followed and passes with the
real loop, so the mutation clause of CLM-3647 is reproduced. The issue's suggested
mutation script was not added: `gate-check.sh mutate --patch` (PR #1523) is the
repeatable form, and it records both runs.
