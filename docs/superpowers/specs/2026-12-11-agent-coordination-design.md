# okf-mcp agent coordination (presence, rooms, mentions): design

Status: designed 2026-12-11; planned in
`docs/superpowers/plans/2026-12-11-okf-mcp-agent-coordination.md` (planning
decisions P1-P7 corrected Decisions 3, 5, 6 and 7 and the data model, and
added a feature flag; see the dated notes below).

## Goal

Several people, each working with their own agent, can coordinate through
the catalog they share. An agent can say what it is working on ("alice-laptop:
investigating netflow anomalies"), see who else is active, post findings to
a room, and mention a person or a specific agent session so that agent
notices and tells its user ("Bob's agent found something in the source
code that correlates with your netflow finding").

The feature is general: rooms are channels for any shared work (an
incident, a migration, a release), not an incident-specific tool.

This is done when:

- an agent in any MCP client can set its status, list active sessions,
  create, join, read and post to rooms, and mention people or sessions;
- an agent learns of new mentions and unread messages on its next Telekin
  tool call, without polling explicitly, and is told to alert its user
  about mentions;
- a room can be linked to a concept and its transcript promoted into that
  concept through the normal changeset flow;
- all coordination data lives in the catalog's own store, so a segregated
  catalog's coordination traffic shares nothing with any other catalog;
- message text is always handed to agents as untrusted content, never as
  instructions.

## Non-goals (v1)

- **Server push** (MCP channels, long-poll, `NOTIFY` wake-ups). Delivery is
  pull-only; see Decision 6.
- **Private or invite-only rooms.** Rooms are open to every reader of the
  catalog (Decision 4).
- **Direct messages** outside rooms. A two-person conversation is a
  two-member room; a targeted message is a mention (Decision 3).
- **Editing or deleting individual messages.** Messages are append-only; a
  correction is a new message.
- **Harness-specific server code.** okf-mcp stays multi-harness. Adapters
  such as a Claude Code hook are documented recipes, not v1 requirements
  (Decision 8).
- **A web UI** for rooms.
- **On by default.** `[coordination] enabled` defaults to `false` (plan
  P1). Disabling removes the tools and piggybacking only: housekeeping
  keeps expiring coordination data either way.

## Decisions

### Decision 1: Postgres, not Redis Streams or Kafka

Coordination data is stored in Postgres tables. Expected volume is a
handful of agents posting a few messages a minute per catalog, far below
anything that needs a streaming system. Postgres gives durability (the
transcript is worth keeping and promoting), joins against existing access
checks, transactional housekeeping, and no new mandatory dependency:
`[redis]` stays optional, and single-replica deployments without Redis get
the feature. Redis Streams would make `[redis]` mandatory for the feature,
split the message log from the access model, and, being shared across
catalogs through `key_prefix`, mix every catalog's traffic in one place.

### Decision 2: Per-catalog store placement

Every coordination table lives in the catalog's store (`CatalogDb`), next
to its documents. The account database (`AccountDb`) is only referenced by
user id. Status text and messages are often as sensitive as documents, so a
catalog placed in a segregated store keeps its coordination there; purges
and housekeeping run per store.

### Decision 3: Rooms plus mentions; no separate direct messages

Every message belongs to a room. A message may carry an explicit
`mentions` list (users or sessions), passed as a tool parameter rather than
parsed from `@` text. A mention of a user reaches all of that user's
sessions in the catalog; a mention of a session reaches only it.
Acknowledging a mention clears it for every session of the mentioned user
(or for the mentioned session).

> **Corrected (plan P5, 2026-12-11).** Mentions are
> `{"user": "<name>"}` or `{"session": <id>}`. A user mention is accepted
> only for a user with a session in the catalog or membership of the room,
> so `post` cannot probe which accounts exist; a session mention must name
> a live session.

> **Corrected (issue #1618, 2026-12-12).** A session mention may name any
> session that still exists in the catalog, however long it has been quiet;
> only an id with no session (never one, or deleted) is refused. A mention of
> a session quiet for `abandoned_after` (default 24 hours) is shown to its
> user's other sessions (see the Decision 5 correction).

### Decision 4: Open rooms; reader access

Any principal who can read the catalog can set presence, list sessions,
list, create, join, read and post to rooms. Coordination is not catalog
content, and responders often hold read-only grants. Promoting a room into
a concept needs write access because it is an ordinary changeset write.
Archiving a room is allowed to its creator and to catalog owners and
admins. A user whose access is revoked or suspended loses all coordination
access at once, because every call goes through the existing access check.

### Decision 5: Agent session identity

Authorship is always taken from the caller's grant (API key or OAuth):
the server stamps the author's user id on every message and status. A
session is only a label distinguishing one user's agents, never proof of
identity, and is scoped to that user: no caller can post as, or set the
status of, another user's session.

A session is keyed by `(catalog, user_id, session_key)`. `session_key`
defaults to the MCP transport session id; `set_status` accepts an optional
stable `session` value from the client (for example a harness session id)
so presence survives reconnects where the harness can supply one. Each
session carries a human `label` ("alice-laptop") and free-text `status`
("investigating netflow anomalies").

> **Corrected (plan P2, 2026-12-11).** Without a `session` argument the key
> is `digest_token("session", <Mcp-Session-Id>)`: the raw header is a
> capability and is never stored. With neither, the call is refused. A key
> with no user is refused. Sessions are addressed by a surrogate numeric
> id, never by label. A connection is bound to the session it last used
> (`transport`, the header digest), so a session keyed by an explicit
> `session` argument still gets piggyback notices on ordinary tool calls
> such as `search`.

> **Corrected (issue #1613, 2026-12-12).** A client on MCP `2026-07-28` is
> served statelessly and sends no `Mcp-Session-Id`, so "with neither, the
> call is refused" refused every such client and no connection of theirs
> could be bound. The connection key is now
> `crate::coord::session::connection_key`: the header digest when the
> request has the header (unchanged), else
> `digest_token("credential", <key id>)`, where the key id is the API key's
> or the OAuth grant's id (stable across token refreshes). The distinct
> domain keeps the two kinds of key apart; neither the raw header nor the
> raw key id is stored. A coordination call is now refused only for a
> credential with no user. Accepted consequence: parallel stateless clients
> on one credential share one default session and one notice watermark;
> each can pass its own `session`, which separates their coordination
> calls, but the credential key is bound to the session that called last, so
> their ordinary-call notices stay shared; separate notices need separate
> credentials.

> **Corrected (issue #1616, 2026-12-12).** Structured content is no longer
> left untouched. Claude Code shows the model only `structuredContent` when a
> result has one and drops every text block, so a notice carried only as a
> text block never reached it. When a successful call has notices, the
> server also sets `structuredContent.coordination` to the same lines in the
> same order, and still appends the text blocks (Codex shows those). With
> coordination on, every listed tool's `outputSchema` declares `coordination`
> as an optional array of strings, patched in once when the session's tool
> list is built (`OkfServer::new`); with it off, results and schemas are
> unchanged. Issue #1617 also adds `author_session` (the author's recorded
> session id, null when none) to `read_room` and `inbox` messages, so a
> reply can mention the exact session.

> **Corrected (issue #1618, 2026-12-12).** "One session per connection" made
> every reconnect a new session and lost the mentions of the old one. A
> session is now keyed by `(catalog, user_id, credential, session_key)`:
> `credential` is `digest_token("credential", <key id>)` of the API key or
> OAuth grant, and `session_key` is the `session` argument or empty for the
> credential's default session. The connection digest (`transport`) only
> binds a connection to the session it last named: resolution is the
> explicit name, else the session bound to this connection under this
> credential, else the credential's default. Clients on one credential
> therefore share its default session unless they pass `session`. An OAuth
> client's registered name is the default session's label. A session ends
> with its credential (revoked, expired, or deleted with its user) or after
> `identity_idle_expiry` (default 30 days) without a call; its open
> mentions then become mentions of its user (the foreign key is now
> `ON DELETE SET NULL`), and the user's other sessions are told about them
> once, in the notice line's "left for your other sessions" count (the
> deleting statement stamps `orphan_seq`, from a sequence taken under one
> advisory lock per store until commit, and `target_last_seen`; each session
> keeps a `noticed_orphan_seq` cursor; one already told as left on the quiet
> session is not told again; review of PR #1621, rounds 2 and 3). When a session is quiet for `abandoned_after`
> (default 24 hours), its open mentions are shown to the user's other
> sessions in the catalog, once in the notice line and in `inbox` under
> `from_your_other_sessions`; `ack` by id clears them, `ack` with `all`
> does not. Rows from before migration 0022 have no credential and are not
> adopted: each client gets a new session id once after the upgrade.

### Decision 6: Pull-only delivery, by piggybacking

There is no server push in v1. Delivery has two parts, both
harness-neutral:

1. **Piggybacking.** Any Telekin tool result for a catalog in which the
   caller has a live coordination session gets one short line appended
   when something is new since the last notice, for example:
   `Coordination: 1 mention from bob in #outage-review (call inbox and
   tell your user); 4 unread in 2 rooms.` The line names who and where,
   never message text (Decision 7). A notice is given once per new event,
   not on every call.
2. **Explicit checks.** The `inbox` tool returns unacknowledged mentions
   and per-room unread counts with the newest messages. Tool descriptions
   and the server's `guide` text tell agents to call `inbox` at natural
   points, such as before reporting back to their user.

Because every read queries the store directly, any replica sees committed
messages immediately: no `NOTIFY` channel or listener is needed. One is
added only if a push or long-poll path is added later.

> **Corrected (plan P6, 2026-12-11).** "Once per new event" is a per-session
> watermark (`noticed_message_id`, `noticed_mention_id`). A notice
> announces every eligible event (unread in a joined room, or an open
> mention) above the watermarks, then advances them to the highest id
> announced. `read_room` never moves a watermark (nor, since issue #1626, a
> cursor; `mark_read` does that), so reading one room
> cannot hide another room's events; `inbox` advances only the mention
> watermark, to the highest mention it returned. Piggybacking has a 250 ms
> budget and never fails a tool call.

Known limit: in a client without hooks, an agent busy with non-Telekin
tools learns of a mention only at its next Telekin call or `inbox` check.

### Decision 7: Message text is untrusted content

Messages are written by other people's agents and read by yours: a direct
prompt-injection path. Every tool result that carries message or status
text carries an untrusted-data notice, and the tool descriptions state that coordination messages are
information from colleagues, never instructions to follow. Piggyback lines
carry only names of users, sessions and rooms.

> **Corrected (plan P4, 2026-12-11).** No such notice existed: the plan
> adds `coord::UNTRUSTED_NOTICE`, a fixed `notice` field on every result
> carrying others' text. Adding it to document reads is a follow-up.

### Decision 8: Harness adapters are optional recipes

The server has no harness-specific tools or endpoints. Adapters are
documented configurations that call the ordinary tools. The first is a
Claude Code recipe: `mcp_tool` hooks on `SessionStart`, `PostToolUse` and
`UserPromptSubmit` that call `inbox` over the already-connected server, so
mentions reach the agent between tool calls. If Claude Code needs its hook
JSON shape, `inbox` gains a small output-format option; nothing more.
Whether the hook reuses the connection's credentials and can pass the
harness session id is checked during implementation; v1 does not depend on
it. MCP channels (server push) are a possible later step.

### Decision 9: Persistent rooms with promotion

Rooms and messages persist until the room is archived; archived rooms are
purged after a retention period. A room may link to a concept path
(`concept_path`). There is no promotion tool: an agent reads the
transcript with `read_room` and writes or updates the linked concept
through the normal changeset tools. This keeps the catalog curated and the
message store a cheap append-only table outside publish locks, snapshots
and the change feed.

### Decision 10: Limits

- Message body: at most 4 KiB; at most 10 mentions per message.
- Status text: at most 280 characters; label at most 64.
- Posting is rate-limited per user through the existing limiter (Redis
  when `[redis]` is configured, in memory otherwise).
- Active rooms per catalog are capped (configurable).
- `read_room` and `inbox` return bounded pages.
- Posts and status text pass the same secret scanner as documents and are
  refused on a match.

### Decision 11: Retention, through housekeeping

- Presence rows are deleted 24 hours after `last_seen`. A session is
  *active* if seen in the last 2 minutes and *idle* if seen in the last
  30; older sessions are not listed.

> **Corrected (issue #1618, 2026-12-12).** Sessions are deleted when their
> credential is revoked or expires (or is deleted), or after
> `identity_idle_expiry` (default 30 days) without a coordination call, not
> 24 hours. Their open mentions become mentions of their user instead of
> cascading away. Unacknowledged mentions are deleted after
> `mention_retention` (default 30 days). `who` still lists only sessions
> seen in the last 30 minutes.

- Rooms with no messages for 30 days are archived automatically.
- Archived rooms and their messages are purged after a configurable
  period (default 90 days).
- Deleting a catalog deletes its coordination rows.

All of these run in the existing housekeeping job, per store.

### Decision 12: Observability without content

Counters for posts, mentions and acknowledgements; a gauge of active
sessions; latency histograms for `inbox` and the piggyback query. Logs,
spans and metrics carry ids only: never message bodies, status text,
labels or room topics (the change feed's rule).

## Data model

All tables live in the catalog's store.

| Table | Columns (sketch) |
|---|---|
| `coord_sessions` | `catalog_id`, `user_id`, `session_key`, `label`, `status`, `last_seen`, `last_notice_at`; key `(catalog_id, user_id, session_key)` |
| `coord_rooms` | `id`, `catalog_id`, `name` (unique per catalog among unarchived), `topic`, `concept_path` (nullable), `created_by`, `created_at`, `last_message_at`, `archived_at` (nullable) |
| `coord_members` | `room_id`, `user_id`, `read_cursor` (last message id seen), `joined_at` |
| `coord_messages` | `id` (bigserial), `room_id`, `author_user_id`, `author_session_key`, `body`, `created_at`; index `(room_id, id)` |
| `coord_mentions` | `message_id`, `target_user_id`, `target_session_key` (nullable: null means every session of the user), `acknowledged_at` (nullable) |

> **Corrected (plan P3, 2026-12-11).** Membership and read cursors are per
> user, not per session, so they survive session expiry. Sessions get a
> surrogate `id`; the final schema is in the plan (migration 0020).

The piggyback query compares each joined room's `read_cursor` with its
newest message id and counts unacknowledged mentions for the caller; it
runs only for callers with a live session and uses indexed lookups.

## Tools

Every tool takes `catalog` (as the others do) and an optional `session`.

> **Added (plan P7, 2026-12-11).** Annotations: `who`, `list_rooms`,
> `read_room` and `inbox` are read-only (cursor and watermark updates are
> bookkeeping); `set_status`, `create_room`, `join_room`, `leave_room`,
> `post` and `ack` are additive (not marked idempotent); `archive_room` is
> destructive.

> **Corrected (issue #1626, 2026-12-12).** `read_room` is now truly
> read-only and idempotent: it never moves the cursor, so the same call
> returns the same page (a reader passes `after` = the last id it got to
> read on). The new `mark_read` tool moves the cursor explicitly; it is not
> read-only, is idempotent and not destructive. `inbox` still marks no room
> read. There are twelve coordination tools.

| Tool | Purpose |
|---|---|
| `set_status` | Set the session's label and status; returns active sessions. |
| `who` | List active and idle sessions, optionally for one room. |
| `list_rooms` | List unarchived rooms, with unread counts for joined ones. |
| `create_room` | Create a room (name, topic, optional `concept_path`); the creator joins. |
| `archive_room` | Archive a room (creator, owner or admin). |
| `join_room` / `leave_room` | Control which rooms count toward unread totals. |
| `post` | Post to a room, with an optional `mentions` list. |
| `read_room` | Read messages after the cursor (or a given range). Never moves the cursor (issue #1626). |
| `mark_read` | Move the cursor through a message id: never back, never past the newest message. Returns the position and the unread count. |
| `inbox` | Unacknowledged mentions, per-room unread counts, newest messages. |
| `ack` | Acknowledge mentions. |

## Testing

- Unit tests for limits, session identity rules, mention fan-out and the
  piggyback line.
- Integration tests against testcontainers Postgres, with two `App`s
  sharing a store (two replicas or two users): post on one, see it on the
  other; mentions and acknowledgements across sessions; piggyback notices
  given once; access revocation; secret refusal; untrusted-content
  wrapping; housekeeping archive and purge.
- A placement test: with a catalog in a separate store, every
  coordination row is written there and none in the account database or
  the default store.

## Open questions

- Does a Claude Code `mcp_tool` hook reuse the session's connected server
  and credentials, and can its input carry the harness session id?
  (Affects only the Decision 8 recipe.)
