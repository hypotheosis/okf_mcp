# M24 Task 12: end-to-end tests and the milestone changelog (issue #1590)

This entry closes milestone 24, agent coordination (epic #1578). Tasks 1 to 11 each have their own entry; this one summarises the feature.

## Added
- `tests/coordination.rs` (a module of the `it` test binary), three tests over real MCP sessions on HTTP:
  - `two_agents_coordinate_across_replicas_on_a_separate_store`: two people's agents on two replicas (shared Postgres and Redis), the catalog on a second store. Both set a status; alice creates a room and bob joins; alice posts a message mentioning bob; bob's next `search` carries the notice and the one after it does not; `inbox` shows the mention with the untrusted-content notice; `ack` closes it; every `coord_*` row is on the catalog's store and none is on `main`.
  - `an_explicitly_keyed_session_is_notified_across_replicas`: bob keys his session with the `session` argument on replica A; his `search` on the same MCP session, served by replica B, carries the notice once.
  - `the_flow_works_without_redis`: the same flow on one server with no `[redis]`.

## What the milestone delivers
- **Presence.** `set_status` publishes a label and a short status for the calling session; `who` lists the sessions active in a catalog (or a room).
- **Rooms.** `create_room`, `join_room`, `leave_room`, `list_rooms`, `archive_room`, `post` and `read_room`: open rooms inside one catalog, readable by anyone who can read the catalog, with an optional `concept_path` so a conversation can be promoted into a concept.
- **Mentions.** A post may mention a person or one agent session. `inbox` returns the open mentions and short previews of unread rooms, and `ack` closes mentions. `inbox` does not move room cursors.
- **Piggybacking.** After any successful tool call except `inbox`, a connection that has used a coordination tool gets one extra text block, `Coordination (<catalog>): ...`, when a mention or unread message is new. One 250 ms budget covers every catalog a call resolved, at most three catalogs, and only catalogs where the caller passes content admission.
- **Untrusted text.** Every result that carries another person's text also carries a `notice` saying it is information, not instructions. Message bodies, statuses and room names never reach span fields, metric labels or job payloads.
- **Storage.** Five tables in the catalog's own store (migrations `0020` and `0021`), so a catalog placed in a segregated store keeps its coordination traffic there. Retention is the hourly `prune_coordination` housekeeping task.
- **Docs.** A guide paragraph (only when enabled), `## Agent coordination` in `docs/operations.md`, and `docs/coordination-claude-code.md`, an optional `mcp_tool` hook recipe.

## Configuration
`[coordination]` is absent or `enabled = false` by default, and then no tool is added and no request runs a coordination query. Keys: `enabled`, `posts_per_minute` (30, 1 to 600), `max_live_rooms` (200, 1 to 10000), `idle_archive_after` (30 days, 1 day to 365 days) and `archived_retention` (90 days, 1 day to 10 years). Metrics: the counters `okf_coord_posts_total`, `okf_coord_mentions_total` and `okf_coord_acks_total`, the histograms `okf_coord_piggyback_duration_seconds` and `okf_coord_inbox_duration_seconds`, the gauge `okf_coord_sessions_active`, plus a `coord_posts` series in each rate-limit counter and the `prune_coordination` outcomes.

- Decision 12's two missing instruments, found by the milestone claims audit: `okf_coord_inbox_duration_seconds` (a histogram around the `inbox` tool) and `okf_coord_sessions_active` (a gauge of sessions seen in the last two minutes, cluster-wide). The gauge is filled by the `cluster_stats` housekeeping task: each store's job counts its active sessions into `cluster_store_stats`, the cluster job sums them into `cluster_stats`, and every replica reads that row, as for `okf_changesets_open`. Accounts migration `0060_coord_active_sessions.sql` adds the two columns.
- `examples/grafana/okf-mcp.json` (version 7): a heatmap and quantile panel for the inbox histogram and a panel for the sessions gauge, which `tests/grafana_dashboard.rs` requires for every exported family (its heatmap count is now 10).
- Tests: `each_inbox_call_is_timed_whether_it_answers_or_fails`, `active_total_counts_sessions_of_every_catalog_seen_since_the_cutoff`, the metrics recorder and family-list tests, and `cluster_stats_are_reported_by_every_replica` (now also checks the gauge).

## Changed
- `docs/operations.md`: the closed-set paragraph said 171 series and 18 counters; it now says 21 counters and 184 series with a breakdown that sums to 184, lists the two new families, and the `task` label list reads as a list again.
- The plan's Task 12 carries a dated correction note.

## Notes
- The claims ledger (`claims.json`) holds one audit of the whole milestone diff, recorded in this PR.
- Follow-ups, none done here:
  - the notice for document reads (plan P4) is not implemented, only tool results carry it;
  - an `inbox` output format shaped for Claude Code hooks, if testing shows the hook needs one (spec Decision 8);
  - channels and push delivery (v2);
  - private rooms (v2);
  - flaky test #1606 (`a_late_catalog_is_bounded_by_the_time_left_in_the_budget`).
