# search: normalized terms, ranked partial matches, labelled misses (issue #1688)

## Added
- Query and indexed text are normalized alike: punctuation split, possessive `'s` and other
  contraction endings dropped, English Snowball stemming (`rust-stemmers`), stopwords dropped from
  the query only and reported in `ignored_terms` (a query of only stopwords searches them).
- Concept path words are a search field ranked below the body (tier 4).
- Every hit carries a flat `match` string right after `path`: `3/3`, or `2/3, unmatched: called`.
- AND-first: all concepts matching every content term are returned; only without any, concepts
  matching at least half of them come back with top-level `partial: true`.
- `miss` on an empty answer: `no concept contains any of: ...` or `nothing reached half coverage;
  closest: <path> k/n (<terms>)`.
- `total` when results are cut at `limit`.

## Changed
- Term tiers are 5-9 (were 4-7); `SearchRank` gains `unmatched`. `search_catalogs` returns a
  `SearchOutcome`.
- Tool and parameter descriptions, `docs/reference/tools.md`, the investigator contract fixture and
  the design spec's `search` row no longer say every term must occur.

## Notes
- The attachment search (`'simple'` text search configuration) is unchanged; moving it to
  `'english'` needs a migration and is left to a follow-up.
- No `min_coverage` parameter; the floor is fixed at 0.5 over content terms.
