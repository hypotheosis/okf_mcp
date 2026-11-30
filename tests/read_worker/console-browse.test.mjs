// Tests of the console's browse links: parse and browseHash (core/router.js)
// and locate (core/locate.js, which pages/browse.js wraps), run with
// `node --test tests/read_worker/` (`just test-worker`). They mirror
// `fromBrowse` in route.test.mjs for the reader. The browser journeys in
// tests/ui_e2e/ cover the same links end to end, slowly.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { consoleModule } from './page.mjs';

const { parse, browseHash } = await consoleModule('core/router.js');
const { locateRoute } = await consoleModule('core/locate.js');

const locate = (hash, fallback = 'selected') => {
    const { page, rest, query } = parse(hash);
    assert.equal(page, 'browse');
    return locateRoute(rest, query, fallback);
};

test('parse splits the page, the decoded segments and the parameters', () => {
    const { page, rest, query } = parse('#/browse/main/a%20b/c%3Fd.md?s=caf%C3%A9');
    assert.equal(page, 'browse');
    assert.deepEqual(rest, ['main', 'a b', 'c?d.md']);
    assert.equal(query.get('s'), 'café');
});

test('parse accepts a hash with or without the slash, and an empty one', () => {
    assert.deepEqual(parse('').rest, []);
    assert.equal(parse('').page, '');
    assert.equal(parse('#/').page, '');
    assert.equal(parse('#browse/main').page, 'browse');
    assert.deepEqual(parse('#/browse//main//a/').rest, ['main', 'a']);
    assert.equal(parse('#/browse').query.size, 0);
});

test('browseHash encodes every segment and the slug', () => {
    assert.equal(browseHash('main'), '#/browse/main');
    assert.equal(browseHash('main', '/a/b.md'), '#/browse/main/a/b.md');
    assert.equal(browseHash('team space', 'a b/c#d?.md', 'a&b/c?'),
        '#/browse/team%20space/a%20b/c%23d%3F.md?s=a%26b%2Fc%3F');
    assert.equal(browseHash('main', 'a.md', ''), '#/browse/main/a.md');
    assert.equal(browseHash('main', 'a.md', null), '#/browse/main/a.md');
});

test('the root and folder routes open an index.md', () => {
    assert.deepEqual(locate('#/browse'), { catalog: 'selected', folder: '', path: 'index.md', section: null });
    assert.deepEqual(locate('#/browse/main'), { catalog: 'main', folder: '', path: 'index.md', section: null });
    assert.deepEqual(locate('#/browse/main/a/b'),
        { catalog: 'main', folder: 'a/b', path: 'a/b/index.md', section: null });
});

test('a document route carries an encoded slug as its section', () => {
    assert.deepEqual(locate('#/browse/main/a/b.md?s=caf%C3%A9-%26-more'),
        { catalog: 'main', folder: null, path: 'a/b.md', section: 'café-&-more' });
    assert.deepEqual(locate('#/browse/main/a/b.md'),
        { catalog: 'main', folder: null, path: 'a/b.md', section: null });
});

test('a folder named x.md is part of the path, not a document with a section', () => {
    assert.deepEqual(locate('#/browse/main/archive.md/topic.md'),
        { catalog: 'main', folder: null, path: 'archive.md/topic.md', section: null });
    assert.deepEqual(locate('#/browse/main/archive.md/topic.md?s=notes'),
        { catalog: 'main', folder: null, path: 'archive.md/topic.md', section: 'notes' });
    assert.deepEqual(locate('#/browse/main/a.md/b.md/c.md?s=x'),
        { catalog: 'main', folder: null, path: 'a.md/b.md/c.md', section: 'x' });
});

test('a slug ending .md survives in the ?s= parameter', () => {
    assert.deepEqual(locate('#/browse/main/a.md?s=notes.md'),
        { catalog: 'main', folder: null, path: 'a.md', section: 'notes.md' });
    assert.deepEqual(locate(browseHash('main', 'a/b.md', 'x.md')),
        { catalog: 'main', folder: null, path: 'a/b.md', section: 'x.md' });
});

test('an empty ?s= is no section', () => {
    assert.equal(locate('#/browse/main/a.md?s=').section, null);
    assert.equal(locate('#/browse/main/a.md?').section, null);
});

test('the old trailing-segment form still opens the section', () => {
    assert.deepEqual(locate('#/browse/main/a/b.md/intro'),
        { catalog: 'main', folder: null, path: 'a/b.md', section: 'intro' });
    assert.deepEqual(locate('#/browse/main/archive.md/topic.md/intro'),
        { catalog: 'main', folder: null, path: 'archive.md/topic.md', section: 'intro' });
    // The parameter wins over a trailing segment.
    assert.equal(locate('#/browse/main/a.md/old?s=new').section, 'new');
});

test('browseHash, parse and locate round trip over generated paths and slugs', () => {
    const catalogs = ['main', 'team space', 'a/b', 'café', 'q?x#y%'];
    const folders = ['', 'a', 'a/b', 'archive.md', 'archive.md/sub', 'x y/z', 'café/日本', '100%/a?b/c#d', 'a&b=c'];
    const files = ['index.md', 'note.md', 'a b.md', 'x.md.md', '#1?.md'];
    const slugs = [null, 'intro', 'a-b', 'café', 'x.md', 'a/b', 'a?b=c&d', '%41', 'with space', '日本'];
    let cases = 0;
    for (const catalog of catalogs) {
        for (const folder of folders) {
            for (const file of files) {
                for (const slug of slugs) {
                    const path = folder ? `${folder}/${file}` : file;
                    const where = locate(browseHash(catalog, path, slug));
                    assert.deepEqual(where, { catalog, folder: null, path, section: slug },
                        `${catalog} | ${path} | ${slug}`);
                    cases += 1;
                }
            }
        }
    }
    assert.equal(cases, catalogs.length * folders.length * files.length * slugs.length);
    for (const catalog of catalogs) {
        for (const folder of folders.filter(Boolean).filter(f => !f.split('/').some(s => s.endsWith('.md')))) {
            assert.deepEqual(locate(browseHash(catalog, folder)),
                { catalog, folder, path: `${folder}/index.md`, section: null });
        }
    }
});
