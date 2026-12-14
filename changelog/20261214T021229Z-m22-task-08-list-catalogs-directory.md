# M22 Task 8: list_catalogs as the tenth allowed tool, and a directory connection

## Added
- `AllowedTool::ListCatalogs` (`list_catalogs`) and its checked-in contract in `contract_tools.json`, recaptured with the ignored capture test.
- `client::connect_directory`: a connection with no catalog that may call only `list_catalogs`. Any other tool fails with `Contract` before anything is sent.
- `DirectoryEntry` and `McpClient::list_catalogs`, which pages through `next`, refuses a repeated cursor (and more than 100 pages), and returns entries sorted by id, flagging suspended catalogs and catalogs named in `unavailable`.
- Tests: no catalog injection and rejection of `catalog`/`catalogs`/`changeset` arguments; the tool is read-only; paging, flags, repeated cursor, refusal of every other tool on a directory connection, a bad page; a real-server directory listing; the 100-page limit, a repeated catalog, and refusal of http, credential and fragment endpoints before any request.

## Changed
- `connect_directory` validates its endpoint like `connect` does (HTTPS, host, no credentials, no fragment) through the shared `config::parse_endpoint`, so the key is never sent in cleartext. Review fix on PR #1649.
- The runner's allowed-tool list is ten tools; the preflight now also requires the server to list `list_catalogs`.
- `contract::check` takes `Option<&str>`; the result of `list_catalogs` is not compared with one catalog because its `catalogs` field is the listing.
- `McpClient.catalog` is `Option<String>`.
- Plan Task 8 carries a dated correction note.
- `McpClient::list_catalogs` merges the flags of a catalog seen on more than one page (suspended and unavailable are ORed) instead of keeping the first sighting.

## Notes
- The security boundary: `list_catalogs` is read-only (asserted from the server's annotations), and a directory connection has no catalog, so it cannot reach any catalog-scoped or write tool. Write tools are not in `AllowedTool` at all.
- `src/mcp/annotations.rs` needed no change.
