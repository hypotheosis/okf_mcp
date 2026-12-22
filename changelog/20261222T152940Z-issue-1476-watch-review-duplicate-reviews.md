# watch-review.sh: duplicate reviews no longer eat the round cap (issue #1476)

## Changed
- A review round is now a distinct commit the bot has reviewed, not a review. `agentic_review_counts` (`lib.sh`) counts distinct `commit_id`s, which `watch-review.sh` (exit 4) and `merge-reviewed.sh` (the `REFUSE` count and the cap merge) both use. A second review of one head, from a re-trigger that raced the bot's own review, is no longer a round.
- `watch-review.sh` does not re-trigger a PR that has no bot review at all while it is under 10 minutes old (`AGENTIC_OPENING_WINDOW`, seconds, default 600): the bot reviews a newly opened PR on its own, so the first `/prrb` only produced a duplicate. It prints `PR <n> is <s> s old with no review yet: ...` once. A failed age lookup decides nothing on that pass, like the other lookups.

## Notes
- The first-push case is the issue's follow-up comment (#1479). A later push to a PR the bot has already reviewed is re-triggered by the usual rules (~90 s without a reaction, ~5 min).
- Tests: new cases in `tools/agentic/tests/run.sh` for both the counting and the opening window; `old_reviews` now gives each review its own commit.
