# search: every unmatched term in a miss, and per-term concept counts (issue #1692)

## Added
- `term_hits` on a `search` miss: for each content term, how many concepts passing the filters
  contain it, summed over the catalogs searched. 0 means the term occurs nowhere. Absent when there
  are hits, when the query has no content terms, or when no catalog was searched.

## Changed
- The `closest:` miss line lists both sides: `closest: /p.md 1/4 (matched: cats; unmatched:
  biscuit, tabby, kitten)`. It was `closest: /p.md 1/4 (cats)`.
- `SearchOutcome` gains `term_hits`.

## Notes
- Counts cover the concepts passing the filters (`type`, `tags`, `status`), not the whole catalog.
- The web search API's JSON does not carry `term_hits`; its `miss` text has the new wording.
