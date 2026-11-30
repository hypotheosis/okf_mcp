# Node tests for the console's browse link parsers (issue #1132)

## Added
- `tests/read_worker/console-browse.test.mjs`: node tests for `parse` and `browseHash` (`core/router.js`) and `locate`, covering an encoded slug, a folder named `x.md`, a slug ending `.md` (in `?s=`), an empty `?s=`, the old `<path>.md/<slug>` form, the root and folder routes, and a round trip `browseHash` -> `parse` -> locate over 2,250 generated catalog, path and slug combinations (no property-testing library). It runs under `just test-worker`, so the `worker` and `test` gates run it (the repository has no CI workflow that runs tests).
- `src/http/ui/js/core/locate.js`: `locateRoute(rest, query, fallbackCatalog)`, the pure body of `locate`.
- `consoleModule()` in `tests/read_worker/page.mjs`, and the loader hook in `esm-hooks.mjs` now also loads `src/http/ui/js/` files as ES modules.

## Changed
- `pages/browse.js`: `locate` is now a one-line wrapper over `locateRoute` that passes `store.catalog` as the fallback catalog. `browse.js` imports DOM-only modules at its top level (`document` is undefined under node), so the logic could not be tested in place. Behaviour is unchanged.

## Notes
- The console embeds `src/http/ui/**` by walking the directory in `build.rs`, so `core/locate.js` is served at `/ui/js/core/locate.js` with no registration.
- The old trailing-segment form cannot carry a slug ending `.md` (it would read as a path); only `?s=` can. The test pins the `?s=` case.
