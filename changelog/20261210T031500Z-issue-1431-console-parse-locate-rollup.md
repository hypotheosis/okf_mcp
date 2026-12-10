# Issue 1431: CLM-1968 re-audited to supported

Date: see the file name (UTC).

CLM-1968 (console browse routes tell a folder named x.md from a document
section, old-form links still work) was refuted only because its child
CLM-1977 (direct unit tests of the console's parse and locate) was. Those
tests exist: `tests/read_worker/console-browse.test.mjs` (commit 879935eb,
#1132), run by the `worker` gate. This change adds no code. It re-audits
CLM-1977, CLM-1971 (its anchor moved when locate's body went to
`src/http/ui/js/core/locate.js`) and the roll-up CLM-1968, all supported.

Mutation proof on head bcd4a80d1b66 (`gate-check.sh mutate`, `worker` gate):
changing locate's `findLastIndex` to `findIndex` fails 3 of 143 tests, and
having `browseHash` write the section as a path segment instead of `?s=`
fails 3 of 143. Both are `failed_as_expected` with real test failures, not
a load failure.
