# Issue #1055: cover revision user recording and the recent_changes caps

## Added
Tests only; no `src/` code outside `#[cfg(test)]` changes.
- `tests/server_oauth.rs`: a publish through an OAuth grant records the
  grant's user (stored `user_id` and the `history` tool's `user`).
- `src/http/api/changesets.rs`: a console session's publish records the
  session's user, not the user of the key that opened the changeset.
- `src/mcp/history_people_tests.rs`: `recent_changes` answers 50 by default
  and never more than 200.
- `src/store/history.rs`: the plan of a cursor page bounded by `since`, with
  and without a person, reads the recent indexes backwards with no sort and
  bounds the scan by the time and the cursor. The seeding of the long history
  is now a shared helper.
- `src/store/repair.rs` and `src/store/catalogs.rs`: repair and starter
  revisions record a null `user_id`, even when the actor carries a user.

## Changed
- `src/http/api/browse.rs`: the recent-changes HTTP test asserts the
  newest revision's `user` and `user_label` instead of only their presence.

## Notes
- The test servers run no housekeeping, so a `user_id` read straight after a
  publish was written by the publish, not by the `backfill_revision_users`
  job (issue #1054). The session test also opens the changeset with a key
  of another user, whom the job would credit instead.
- Expected `user` for repair and starter revisions: null. They have no
  changeset, so neither the publish nor the backfill can name a person.
