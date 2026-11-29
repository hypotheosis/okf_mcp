# Issue #267: OAuth grants' catalogs are editable by id

## Added

- `PUT /api/v1/me/grants/{id}/catalogs` (console session only): a user sets
  the catalogs and per-catalog levels of one of their own OAuth grants.
  Self-issued grants stay within the ceiling, read in the edit's own
  transaction; grants from an admin-minted sign-in code may only be narrowed
  (409 naming the catalog on a widening). Another user's grant, a key's id
  and an unknown id all answer the same 404.
- My grants: each grant's drawer has a Catalogs editor (`components/grant-catalogs.js`).
- Audit action `key.catalogs_changed`, with the catalogs and levels before and
  after.
- `store::oauth::grant_edit::set_own_catalogs`.

## Changed

- `within_ceiling` moved from `http/api/me.rs` to `store::ceiling`, shared by
  the key route and the grant edit.
- The admin routes' audit entries (`key.catalog_granted`, `key.catalog_ungranted`) now also list the catalogs and levels before and after.
- Documented that the admin routes `PUT|DELETE /api/v1/keys/{id}/catalogs/{c}`
  work on OAuth grants, and tested them. They already took the grant row
  `FOR UPDATE` in the same position as the new edit.

## Notes

- Narrow-only is measured against the grant's current levels, so a grant
  narrowed once cannot be widened again.
- Lock order: user rows, grant row `FOR UPDATE` (waits for a token use's
  `FOR SHARE`), catalogs, `admin_generation` bump.
- Review fix: the `before` and `after` snapshots of `key.catalogs_changed`, `key.catalog_granted` and `key.catalog_ungranted` are in `OWNER_REDACTED`, so a team owner never reads another team's catalog names and levels through the audit listing or export; every-catalog admins and the CLI still see them.
