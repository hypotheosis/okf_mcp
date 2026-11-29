# Issue 1196: bullet-line link helpers read links inside fenced code blocks

#1195 made link detection skip code, except in three helpers that called `find_links` on one
`* ` or `- ` line at a time and so could not see a fence around it.

- `markdown::doc_lines` yields each line with its links and whether it starts inside a code
  block, from the whole document's code ranges (`link_lines` now wraps it).
- `leading_link_to` (via `set_listing_summary_text`) reads the line's links from `doc_lines`.
- `first_raw_listing` (the legacy raw-bullet scan) skips bullets inside a code block, and
  `rewrite_raw_listing_text` takes the first equal line outside one, the line the scan found.
- `relinked_bullet` rewrites only the links `unlist_listing` found in context, so a link in a code
  span that closes on a later line is left alone.

`okf.py` is frozen (the server has been the source of truth since the 2026-11-06 cutover), so the
Rust side diverges from it on purpose. The parity goldens hold no fenced bullet, so none changes.

Also: `join_hint` (src/mcp/mod.rs) got `#[tracing::instrument]`; main's dylint gate was red on it.

The claims audit found a fourth single-line caller: `prose_lines` and `mask_links`
(src/okf/analysis/links.rs), which tracked backtick fences only. `prose_lines` now takes its
code blocks from `doc_lines`, so tilde fences, unclosed fences and indented blocks are skipped too.
