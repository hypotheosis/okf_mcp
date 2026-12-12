# Issues #1616 and #1617: the coordination notice in structuredContent, and author_session

## Added
- `structuredContent.coordination` (#1616): when a successful call has coordination notices, the same lines, in the same order, as an array of strings, besides the text blocks. No key when there is no notice, none on an error, none with coordination off.
- With `[coordination] enabled`, every listed tool's `outputSchema` declares `coordination` as an optional array of strings. It is patched in once, when `OkfServer::new` builds the session's tool list (`with_coordination_property`), not per output type.
- `Message.author_session` (#1617): the author's session id as recorded when the message was posted, null when none was recorded. In `read_room` and `inbox`.
- Tests: `the_notice_is_in_the_text_and_in_structured_content`, `every_listed_schema_declares_coordination_only_while_it_is_enabled`, and `read_room_and_inbox_carry_the_authors_session_id_even_after_it_expires`; `errors_get_no_notice` and `disabled_coordination_runs_no_piggyback_query` also check there is no key.

## Changed
- The test `the_notice_is_appended_after_the_result_and_leaves_structured_content_alone` is now `the_notice_is_in_the_text_and_in_structured_content`.
- Spec Decision 5 and the plan's piggyback task have a dated correction (structured content was said to be untouched). `docs/operations.md` and `docs/coordination-claude-code.md` describe both fields.

## Notes
- Cause: all tools return `Json<T>`, so every result has `structuredContent`, and Claude Code (2.1.346) shows the model only that and drops text blocks, so it never saw a notice. An extra key inside `structuredContent` does reach it.
- `docs/reference/tools.md` is rendered from `OkfServer::tools()`, the coordination-off list, so it is unchanged; the field is documented in `docs/operations.md`. The investigator contract also compares against `OkfServer::tools()` and is unaffected.
- `author_session_id` has no foreign key and pruning sessions does not touch messages, so an expired author's id stays on its messages while `author_label` goes null. A mention of that session is refused.
