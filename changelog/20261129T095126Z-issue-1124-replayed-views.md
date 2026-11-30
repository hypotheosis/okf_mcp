# Issue #1124: get_concept and search mark replayed views

## Added
- `get_concept`'s result and each `search` hit gain optional `replayed` and
  `replay_error`, with `read_document`'s names, types and meaning (#792):
  `replayed: true` when the read through a `changeset` shows a stale,
  replayable entry (a concept's `stamp`, `review`, `question`, `unquestion`,
  `add_source` or `remove_source` edit, or a log or index entry) redone on the
  current published text, as publish would write it; `replay_error` (and no
  `replayed`) when publish cannot replay the entry and the read shows its
  stored text. Both are left out of the JSON otherwise, and without a
  `changeset`.
- `View::replay_marks`: the one place that turns a view's replay state into
  the two fields; `read_document`, `get_concept` and `search` all call it.
- Tests (`mcp::writes::frontmatter_replay_tests`): a stale `stamp` read
  through its changeset shows both stamps and `replayed: true`; a replay that
  fails shows `replay_error` and the stored text; the same two for a `search`
  hit; reads without a changeset, and through a changeset with nothing stale,
  carry neither field. `investigator_replies_may_carry_the_optional_replay_fields`
  checks the investigator's reply validation accepts the fields and rejects
  a wrongly typed one.

## Changed
- `src/investigator/contract_tools.json`: the output schemas of `get_concept`
  and `search` list the two optional properties (never in `required`) and the
  new descriptions. The investigator checks every reply against this
  schema and refuses a property it does not name, so the file had to move
  with the tool. The investigator reads without a changeset, so its replies
  never carry the fields.
- The `get_concept` and `search` tool descriptions, and `docs/reference/tools.md`
  (regenerated), name the marks.
- `GET /search` hits are `LabeledHit`s, so they would carry the fields too,
  but that route reads no changeset, so they are never present.

## Notes
- `search` reads the marks from the view of each hit's catalog, by the hit's
  path. Hits in a catalog that is not the changeset's carry neither field.
