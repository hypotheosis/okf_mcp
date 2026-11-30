# Issue 1344: publish across a user's connections, and an admin lint override

## Added

- Same-user recovery. A credential with `write` on a catalog may list
  (`list_changesets`), inspect (`pending_changes`) and publish (`publish`) a
  changeset another credential of the same user opened (another key or OAuth
  connection), from a key, a connection or the user's console session.
  The opener's user comes from its key row (`api_keys.user_id`), never from
  actor labels, client names or user names: a `session:<name>` id matches no
  one, so a user created later under a reused name inherits nothing. The console and `/api/v1/changesets` follow.
- `ListedChangeset.own` (and the API's `own`): false for a credential of the
  same user, or an admin's view of another key's changeset.
- `override_lint` on the `publish` tool and `POST /api/v1/changesets/{handle}/publish`
  (default false, admin only). It waives `LintFailed` and nothing else; the
  waived errors come back as `lint_overridden`, and the `catalog.published`
  audit entry records `lint_override` and `lint_errors_overridden`.
- Console: the Changesets page lists the user's other credentials' changesets
  and, for an admin, draws an unticked "Publish even if lint reports errors"
  box with a warning, and lists the waived findings after the publish.
- Tests: MCP (`mcp::changesets::shared_tests`), store, HTTP and browser
  journeys for recovery, isolation, the narrow operations, the override and
  attribution.

## Changed

- `list_changesets`, `pending_changes` and `publish` resolve a handle with
  the new `ToolContext::changeset_shared`. `pin` (reads through a changeset),
  edits, `discard` and `revert` still use the owning-key-or-admin rule and
  refuse a same-user handle with `UnknownChangeset`.
- A non-admin's `override_lint` is refused with `Forbidden` (HTTP 403) before
  the handle is looked up, so it reveals nothing about handles.
- Revisions and audit entries name the credential that publishes, as before.
- The store filter behind `list_open` takes a set of key ids.
- README, `docs/operations.md` and `docs/reference/tools.md` describe the new
  visibility, the override and the 403.

## Notes

- Keys no user owns keep the owning-key-only rule. Unauthorized handles stay
  indistinguishable from nonexistent ones (`UnknownChangeset`, 404).
- No migration. No CI runs the checks; they run through `tools/agentic/gate.sh`.
