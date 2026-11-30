# Issue #890: say which routes are open, and test the open-route list

The docs said every route but `/healthz` needs a bearer key (`README.md`) and that "only `/healthz` is open" (`docs/operations.md`). The code is right and the docs had fallen behind: the console (M9), OAuth (M10) and sign-in (M12) added routes that take no bearer key on purpose. Nothing tested which routes are open.

## Added
- `src/http/open_routes_tests.rs`, two tests:
  - `every_registered_route_is_listed` scans the non-test code of `src/http` and `src/oauth` for every path passed to `.route(`, `.route_service(`, `.nest(` or `.nest_service(` (a named `const` path is looked up), and fails, naming the file and path, when one is not in the test's `ROOT_ROUTES` list or is no longer registered. Routes registered under `src/http/api/` need no entry: they are probed as `/api/v1` routes.
  - `only_the_listed_routes_are_open` sends each listed route, and each `/api/v1` route the scan found, a request with no credentials to the real `router`, with every method. A keyed or `/api/v1` route must answer with the credential gate's 401 (`WWW-Authenticate: Bearer`) or 405 and at least once the 401; an open route must never be behind that gate, must be served when its feature is on, and must be 404 when it is off. It runs against three routers: no `public_url`, `public_url` set, and an OIDC provider as well.

## Changed
- `README.md`: the deployment sentence says the MCP and archive routes need a bearer key and points to the "Routes" section for the routes open by design and the `/api/v1` session cookie.
- `docs/operations.md`: "Only `/healthz` is open" now says that of the four routes in the table only `/healthz` is open, names the other open routes, cross-references "OAuth connectors", "Signing in and self-service" and "Web console", and says what the test covers.

## Notes
- What the guard catches: a route registered by a literal (or `const`) path in the non-test code of `src/http` or `src/oauth` that the list does not name; a listed route that stops answering as listed; a keyed or `/api/v1` route that stops being refused without a credential. What it does not catch: a route registered outside those two directories, a route in a `#[cfg(test)]` module or placed after a file's first test module or in a `*_tests.rs` or `testing.rs` file, a route listed as open that should be keyed, or a wildcard route that is not served. A path argument that is not a literal or a bare `const` name fails the scan loudly, and a `.fallback(` outside `src/http/api/` is reported. A probe alone cannot find a route nobody listed, which is why the scan is there.
- Mutation check (the three were applied together in one run, then reverted; each failure names its own route): a new `/debug/open` route in `router` (caught by the scan only, naming `src/http/mod.rs` and the path); the archive routes moved out of `require_key` (caught by the probe, naming `/catalogs/x/export` and `/catalogs/x/import`); a `/leak` route added to `api::routes` after `require_principal` (caught by the probe, naming `/api/v1/leak`).
- The sign-in form answers 401 to a bad password. That 401 has no `WWW-Authenticate` challenge, so the guard tells it apart from the credential gate's refusal by the challenge.
- The M9 web-console spec's "`/api/v1/*` sits behind `require_key`" is stale in the same way; it is a historical spec and is left as it is.
