# Issue 1350: a changeset belongs to the user who opened it

## Fixed

- `lint` with `changeset` returned `UnknownChangeset` for a changeset another
  credential of the same user opened, although `pending_changes` and `publish`
  accept it (issue #1344).

## Changed

- Product rule: the user is the unit of access. Every tool and route that
  takes a changeset handle now resolves a changeset any credential of the
  opener's user opened: reads through it (`get_concept`, `read_document`,
  `search`, `cited_by`, `lint`, `links_report`, `sprawl`, `oldest`,
  `open_questions`), the edit tools, `revert`, `discard`, `pending_changes`,
  `publish`, `list_changesets`, and the HTTP routes (`DELETE
  /api/v1/changesets/{handle}` included).
- Each credential's own access still limits it: `read` on the catalog to read
  a draft, `write` to edit, revert, discard or publish (a read key of the user
  gets `Forbidden` there). Another user's credential, and a made-up handle,
  still get the identical `UnknownChangeset`; admin behaviour is unchanged; a
  key no user owns keeps the owning-key rule.
- `ToolContext::changeset` and `pin` resolve under that rule by default;
  `changeset_shared` and the private `Sharing` enum are gone (nothing needed
  the owner-only path any more).
- `list_changesets` lists the user's other credentials' changesets in every
  catalog the caller reaches (it was `write`).
- Closing another key's changeset records `catalog.changeset_discarded` with
  `reason` `admin` (an admin) or `same_user` (another credential of the
  opener's user).
- Console: the changeset drawer offers Discard for a write credential on any
  of its user's changesets, not only the opener's rows.
- `open_changeset`'s description and `docs/reference/tools.md` (regenerated),
  README and `docs/operations.md` state the user-level rule.

## Notes

- Two connections of one user editing one changeset take turns on the
  changeset's write queue and row lock, as two connections of one key did;
  a test edits two paths at once.
- No migration.
