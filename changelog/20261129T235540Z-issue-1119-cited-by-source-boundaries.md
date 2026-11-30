# Issue #1119: tests for the cited_by sources listing boundaries

## Added

Three tests in `src/mcp/cited_by.rs` for the no-filter `cited_by` listing
(`CitedSource`, `SourceTally`), plus a `many_sources` helper that builds
`count` distinct sources in one concept (so 201 sources cost one concept):

- `no_filter_clamps_a_larger_limit_to_200_and_truncates_only_above_it`: with
  `limit` 100000, a catalog of 201 sources returns 200 (`s000` to `s199`) and
  `truncated` is true; a catalog of exactly 200 returns 200 and `truncated`
  is false.
- `no_filter_keeps_resources_differing_in_case_apart_but_merges_id_case`: the
  same id with resources `Diary` and `diary` is two sources, while ids
  differing only in case merge, as `SourceMatch` compares.
- `no_filter_orders_equal_counts_with_the_same_id_by_resource`: three
  sources with one citation each and the same id come back ordered by
  resource, though cited in the reverse order from three concepts.

## Changed

- Nothing in production code. `claims.json` gains the claims from the audit of this change.

## Notes

- The code agrees with the issue: `truncated` is `sources > limit`, so it is
  false at exactly 200.
- Mutation checks (each restored): removing `.min(MAX_LIMIT)` fails the clamp
  test; lowercasing the resource in the grouping key fails the case test;
  reversing the resource comparison in `SourceTally::top` fails the
  tie-break test.
