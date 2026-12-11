# Issue 1520: tell models more firmly that publish waits for edits

In the 2026-12-07 staging swarm wave, 3 of 19 sessions sent `create_concept` and `publish`
together; `publish` ran on an empty changeset and returned `published: false`. One more sent
`create_concept` and `add_source` together (`NotFound`). Every session recovered, at the cost
of a wasted call.

Wording about order only; nothing about whether to save changed.

- `publish`'s description now gives the rule as its second sentence: "Call it alone, after
  every edit has returned: never in the same turn as an edit." The first 31 characters stay
  "Final step of saving to memory." (pinned by #1174).
- `INSTRUCTIONS` (and the bullet in `src/mcp/reference.rs`) name `publish` after an edit
  beside the existing examples of a call that must wait.
- `create_concept`'s description says to wait for it to return before `add_source` or
  `publish`.
- `docs/reference/tools.md` regenerated.

Sizes in characters, before to after: `INSTRUCTIONS` 1784 to 1809, `publish` 1720 to 1801,
`create_concept` 992 to 1048. No length limit applies to `INSTRUCTIONS`, `publish` or `create_concept`, so none was added or hit.

Tests: the #758 instructions test also asserts the new example; a new test in
`src/mcp/openings_tests.rs` pins `publish`'s first two sentences and the `create_concept`
clause; the MCPJam tool-descriptions scenario checks the same on the live tool list.

Not in this change: the follow-up check on a later staging swarm (fewer than 3 in 19 sessions
sending `publish` with its edits, with saved-when-asked no lower).
