// Splits a parsed '#/browse/...' route (core/router.js `parse`) into what the
// Browse page shows. No imports, so tests/read_worker loads it in node.
//
// rest is [catalog, ...path segments]; a path ends at its LAST segment ending
// in '.md' (a folder may be named 'x.md'). The section is the '?s=' parameter,
// else one trailing segment after the document (the old '<path>.md/<slug>'
// links). With no '.md' segment the route names a folder's index.md.
// fallbackCatalog is used when rest names no catalog.
export function locateRoute(rest, query, fallbackCatalog) {
    const catalog = rest[0] ?? fallbackCatalog;
    const parts = rest.slice(1);
    const file = parts.findLastIndex(part => part.endsWith('.md'));
    if (file === -1) {
        return { catalog, folder: parts.join('/'), path: [...parts, 'index.md'].join('/'), section: null };
    }
    const old = parts.slice(file + 1).join('/');
    return { catalog, folder: null, path: parts.slice(0, file + 1).join('/'), section: query.get('s') || old || null };
}
