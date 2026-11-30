// A module-load hook for the reader's page modules (src/http/read/js/*.js).
// They are ES modules, but the repository has no package.json, and Node
// loads a .js file without one as CommonJS (a newer Node guesses, with a
// warning). This hook loads them as ES modules; page.mjs registers it.
//
// It also maps the imports of a screen loaded with the `?doubles` query
// (tree.js, catalogs.js and their tests; icons.js is doubled too) to the test doubles in tree-doubles/, so the
// screen runs in Node with a fake DOM and controlled reads, with no change
// to the screen itself.
const PAGE = new URL('../../src/http/read/js/', import.meta.url).href;
// The console's modules (src/http/ui/js/) load as ES modules the same way,
// through `consoleModule` in page.mjs: the pure ones (core/router.js,
// core/locate.js) and, loaded with `?doubles`, a core/ helper whose `./dom.js`
// becomes the fake DOM (core/paged.js, paged.test.mjs).
const CONSOLE = new URL('../../src/http/ui/js/', import.meta.url).href;
const CONSOLE_CORE = `${CONSOLE}core/`;
const DOUBLES = new URL('./tree-doubles/', import.meta.url).href;
const DOUBLED = new Map([
    ['/ui/js/core/dom.js', 'dom.mjs'],
    ['../api.js', 'api.mjs'],
    ['../cache.js', 'cache.mjs'],
    ['../parts.js', 'parts.mjs'],
    ['../icons.js', 'icons.mjs'],
]);

export async function resolve(specifier, context, nextResolve) {
    const parent = context.parentURL ?? '';
    if (parent.startsWith(`${PAGE}screens/`) && parent.endsWith('?doubles') && DOUBLED.has(specifier)) {
        return { url: `${DOUBLES}${DOUBLED.get(specifier)}`, shortCircuit: true };
    }
    if (parent.startsWith(CONSOLE_CORE) && parent.endsWith('?doubles') && specifier === './dom.js') {
        return { url: `${DOUBLES}dom.mjs`, shortCircuit: true };
    }
    return nextResolve(specifier, context);
}

export async function load(url, context, nextLoad) {
    if (!url.startsWith(PAGE) && !url.startsWith(CONSOLE)) return nextLoad(url, context);
    return nextLoad(url, { ...context, format: 'module' });
}
