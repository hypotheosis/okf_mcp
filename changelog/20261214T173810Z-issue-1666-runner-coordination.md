# Issue 1666 (part A): the maintenance runner accepts and ignores `coordination`

## Added
- `mcp::coordination_shape()`, the one definition of the notice property's shape (an array of
  strings). The server builds the property from it and the runner compares against it.
- Contract tests that build the server through `OkfServer::new` with coordination on and off,
  and tests that a result carrying a `coordination` array passes with the key dropped.

## Changed
- `contract::same_contract` removes `properties.coordination` from the server's output schema
  when it has exactly that shape; any other shape, a `required` entry or any other extra
  property is still refused.
- `contract::result` (which also covers the `list_catalogs` directory result) and
  `collection_result` (get_concept, history, search, read_revision) drop a top-level
  `coordination` array of strings before the schema check.
- `docs/operations.md` says the runner accepts and ignores `coordination`.

## Notes
- Before this, `okf-maintenance` exited 2 against any server with `[coordination] enabled`.
  The contract test compared against `OkfServer::tools()`, which is before `OkfServer::new`
  adds the property.
- Part of #1666. Hiding the runner-only `maintenance_*` tools from ordinary keys is part B.
