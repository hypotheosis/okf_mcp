# Issue #1613: agent coordination for stateless MCP clients

## Added
- `coord::session::connection_key(principal, parts)` and `CREDENTIAL_DOMAIN`: the one place that says what "this connection" is for coordination. It is the `Mcp-Session-Id` digest when the request has the header, else `digest_token("credential", principal.key_id)`.
- `mcp::testing::StatelessProbe`: a test client that speaks MCP `2026-07-28` (no `initialize`, no `Mcp-Session-Id`; `MCP-Protocol-Version`, `Mcp-Method`, `Mcp-Name` and the SEP-2575 `_meta` keys on every request), and asserts the server gave it no session.
- Tests: `coord::session` unit tests (credential key without a header, stable per credential, different between credentials, header digest never equal to the credential digest); `the_recipient_is_keyed_by_the_session_header_else_by_the_credential`; and the HTTP test `a_stateless_client_needs_no_session_and_gets_its_notice_once` (`set_status` and `join_room` with no `session`, a mention from another user, then the notice on the first `search` and not on the second).

## Changed
- `coord::session::caller` no longer refuses a call with neither a `session` argument nor the header; it refuses only a credential with no user. `Caller.transport` is always the connection key.
- `coord::piggyback::recipient` uses the same key, so a stateless client's ordinary tool calls carry the coordination notice.
- The `session` parameter's description adds that agents sharing one credential without an MCP session should each pass their own, and that notices on other tools still follow the credential (`docs/reference/tools.md` regenerated). Distinct `session` values separate coordination calls only: the credential key is bound to the session that called last, so separate notice lines need separate credentials (from the review of PR #1614).
- Docs: the spec's Decision 5 and the plan's P2 have a dated correction; `docs/operations.md` ("How an agent is identified", "Privacy and trust", protocol versions) and `docs/coordination-claude-code.md` describe the credential key.

## Notes
- Root cause: rmcp 3.8 serves a client that negotiates `2026-07-28` statelessly, with no `Mcp-Session-Id`. Coordination keyed both the default session and the piggyback binding on that header, so such a client (Claude Code over OAuth, the MCPJam swarm) was refused on every call without `session` and never got a notice.
- `key_id` is the API key's id, or for OAuth the grant's id (`Principal::from(KeyRecord)`; `oauth::access` tests assert `principal.key_id == grant`), so token refreshes keep the key.
- Accepted consequence: parallel stateless clients on one credential share one default session and one notice watermark. Each can pass `session` to get its own, which binds the credential key to it.
- Stateful clients are unchanged, and `mcp/mod.rs`'s telemetry `session_digest` still reports only the header.
