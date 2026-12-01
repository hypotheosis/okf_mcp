# Issue #946: doc comments that described the removed poll loop as current

## Cause

Milestone 18 removed the poll loop (`src/app.rs` says so), but some comments
still named it as the thing that prunes OAuth rows or that makes a write visible
to the caches. Comments only, plus two assertion message strings (`"visible at once"` in
`src/http/api/catalogs.rs` and `labels_tests.rs`); no behaviour differs.

## Change

Each comment now names what does the job:

- OAuth prunes (`store/oauth/clients.rs`, `store/oauth/codes.rs` twice,
  `store/email_tokens.rs`): housekeeping's `prune_oauth` task, with the cut-offs
  it passes (24 hours for unbound registered clients, 7 days for expired codes
  and emailed links).
- `http/api/keys.rs`: the handler applies the write's own change messages before
  it answers, so the key works on the next request.
- `http/api/access_tests.rs`: "without the poll" became "without applying its
  change message"; the replaced-catalog helper's "poll" became the
  `apply_reconnect` catch-up that it calls.
- `oauth/authorize.rs`, `oauth/access.rs`, `http/api/oauth.rs`: the label reload
  is a catch-up by `apply_reconnect`; lib apps run no subscriber or listener;
  codes are not cached, so there is no change message to apply.

`src/shared/announce.rs` already names the change feed and `catalog_ttl`. The
past-tense mentions (`src/app.rs`, `src/housekeeping.rs`, `src/invalidate.rs`)
and the `timing.poll` worker intervals in housekeeping and mail (real, current
polling of the job queue) are unchanged, as are the plans under
`docs/superpowers/plans/`.

The claims audit found more comments in the same class, also reworded:
`src/cli/admin.rs` (settings writes reach a running server through the change
feed), `src/mcp/maintenance/work.rs` and `src/http/api/me.rs` (the test helpers
apply the change messages), and the "polled at once" remarks in
`src/http/api/catalogs.rs` and `src/http/api/labels_tests.rs`, and the same in `src/http/api/people.rs`
(two test comments), `labels_tests.rs` (the `put` helper doc) and `catalogs.rs`
(an assertion message).
