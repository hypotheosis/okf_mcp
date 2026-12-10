# Issue 1429: CLM-1872 re-audited to supported

Date: see the file name (UTC).

CLM-1872 says that `index` with a different summary changes nothing for an
already-listed concept whose bullet is raw (no leading link resolves to it),
and keeps the note pointing at `repair_indexes`. When it was audited no test
passed a different summary for a raw bullet. Commit d5e1fb1b added that
check to `index_does_not_duplicate_an_old_raw_bullet`
(`src/okf/ops/log_index.rs`, every awkward name except `100%.md`, which
still resolves and is an ordinary listing): `touched` empty, file text
unchanged, note names `repair_indexes`.

This change records the proof that the check bites and re-audits the claim.
No source or test change was needed.

- Mutation check (`gate-check.sh mutate --patch`, narrow gate, filter
  `index_does_not_duplicate_an_old_raw_bullet`, record in
  `target/gate-records/57270e759e07.jsonl`): `set_listing_summary_text`
  made to fall back to any line naming the concept, so a raw bullet is
  re-described. The test failed at the `other.touched.is_empty()` assert
  (`failed_as_expected`, tree restored). A first attempt did not compile
  (exit 101, no test run) and proves nothing; it was redone.
- `claims.json`: CLM-1872 has a `supported` verdict with the test and the
  mutation run as evidence.
