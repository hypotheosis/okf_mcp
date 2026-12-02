// Tests of the concept screen's attachments (src/http/read/js/attachments.js
// and screens/attachments.js), run with `tools/agentic/gate.sh worker`: the
// list, the images drawn inline, the purged marker, and that a hostile name
// is only ever text. The section loads with the fake DOM (esm-hooks.mjs).
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { page } from './page.mjs';

const { isInlineImage, attachmentHref, fileSize, attachmentEntries, INLINE_IMAGE_TYPES } = await page('attachments.js');
const { attachmentsSection } = await page('screens/attachments.js', '?doubles');

const FILES = [
    { path: '/a.files/diagram.png', size: 2048, media_type: 'image/png', purged: false },
    { path: '/a.files/notes.txt', size: 6, media_type: 'text/plain', purged: false },
    { path: '/a.files/gone.png', size: 3, media_type: 'image/png', purged: true },
];

/** The nodes of `nodes` (and their descendants) matching `keep`. */
function find(nodes, keep) {
    const found = [];
    const walk = node => {
        if (!node || typeof node !== 'object') return;
        if (keep(node)) found.push(node);
        node.children?.forEach(walk);
    };
    [nodes].flat(Infinity).forEach(walk);
    return found;
}

const text = node => (typeof node === 'string' ? node : (node.children ?? []).map(text).join(' '));

test('exactly png, jpeg, gif and webp are drawn inline, whatever the case or parameters', () => {
    assert.deepEqual([...INLINE_IMAGE_TYPES], ['image/png', 'image/jpeg', 'image/gif', 'image/webp']);
    for (const type of ['image/png', 'IMAGE/JPEG', 'image/gif; charset=binary', ' image/webp ']) {
        assert.equal(isInlineImage(type), true, type);
    }
    for (const type of ['text/plain', 'application/pdf', 'image/bmp', 'image/', '', undefined, null]) {
        assert.equal(isInlineImage(type), false, String(type));
    }
});

test('svg_is_never_inlined', () => {
    for (const type of ['image/svg+xml', 'IMAGE/SVG+XML', 'image/svg+xml; charset=utf-8', 'image/svg', 'text/xml']) {
        assert.equal(isInlineImage(type), false, type);
    }
    const section = attachmentsSection('main', [
        { path: '/a.files/logo.svg', size: 10, media_type: 'image/svg+xml', purged: false },
        // A name that looks like an image does not make a type one.
        { path: '/a.files/sneaky.png', size: 10, media_type: 'image/svg+xml', purged: false },
    ]);
    assert.equal(find(section, node => node.tag === 'img').length, 0);
    // Both still list, as downloads.
    assert.equal(find(section, node => node.tag === 'a').length, 2);
});

test('the link is the reader route, encoded, with no token or bucket address in it', () => {
    assert.equal(attachmentHref('main', '/a.files/pic.png'), '/api/v1/catalogs/main/attachments/a.files/pic.png');
    assert.equal(
        attachmentHref('my cat', '/dir/a b.files/x?#%.png'),
        '/api/v1/catalogs/my%20cat/attachments/dir/a%20b.files/x%3F%23%25.png',
    );
});

test('sizes read in binary units', () => {
    assert.equal(fileSize(0), '0 B');
    assert.equal(fileSize(512), '512 B');
    assert.equal(fileSize(1536), '1.5 KiB');
    assert.equal(fileSize(3 * 1024 * 1024), '3.0 MiB');
    assert.equal(fileSize(undefined), '0 B');
});

test('a concept without attachments draws nothing', () => {
    assert.equal(attachmentsSection('main', undefined), null);
    assert.equal(attachmentsSection('main', []), null);
});

test('the list shows name, type, size and a download link, and marks a purged file removed', () => {
    const section = attachmentsSection('main', FILES);
    const rows = find(section, node => node.attrs?.id === 'attachments')[0];
    const [png, txt, gone] = rows.children;
    assert.equal(png.tag, 'a');
    assert.equal(png.attrs.href, '/api/v1/catalogs/main/attachments/a.files/diagram.png');
    assert.match(text(png), /diagram\.png/);
    assert.match(text(png), /image\/png/);
    assert.match(text(png), /2\.0 KiB/);
    assert.equal(txt.attrs.href, '/api/v1/catalogs/main/attachments/a.files/notes.txt');
    // A purged file has no link and says so.
    assert.equal(gone.tag, 'div');
    assert.equal(gone.attrs.href, undefined);
    assert.match(text(gone), /gone\.png/);
    assert.match(text(gone), /removed/);
    assert.match(text(find(section, node => node.attrs?.class === 'sec')[0]), /Attachments · 3/);
});

test('png, jpeg, gif and webp are drawn inline through the same route; others and purged files are not', () => {
    const section = attachmentsSection('main', [
        { path: '/a.files/a.png', size: 1, media_type: 'image/png', purged: false },
        { path: '/a.files/b.jpg', size: 1, media_type: 'image/jpeg', purged: false },
        { path: '/a.files/c.gif', size: 1, media_type: 'image/gif', purged: false },
        { path: '/a.files/d.webp', size: 1, media_type: 'image/webp', purged: false },
        { path: '/a.files/e.pdf', size: 1, media_type: 'application/pdf', purged: false },
        { path: '/a.files/f.png', size: 1, media_type: 'image/png', purged: true },
    ]);
    const images = find(section, node => node.tag === 'img');
    assert.deepEqual(images.map(node => node.attrs.src), [
        '/api/v1/catalogs/main/attachments/a.files/a.png',
        '/api/v1/catalogs/main/attachments/a.files/b.jpg',
        '/api/v1/catalogs/main/attachments/a.files/c.gif',
        '/api/v1/catalogs/main/attachments/a.files/d.webp',
    ]);
    assert.ok(images.every(node => node.attrs.loading === 'lazy' && typeof node.attrs.onerror === 'function'));
    assert.deepEqual(images.map(node => node.attrs.alt), ['a.png', 'b.jpg', 'c.gif', 'd.webp']);
});

test('a hostile file name is only ever text or an attribute value, never markup', () => {
    const name = '<img src=x onerror=alert(1)>"\'.png';
    const section = attachmentsSection('main', [{ path: `/a.files/${name}`, size: 1, media_type: 'image/png', purged: false }]);
    // h() builds elements, so the name sits in a text node and in attribute values.
    const link = find(section, node => node.tag === 'a')[0];
    assert.match(text(link), /<img src=x onerror=alert\(1\)>/);
    assert.equal(link.attrs.href, `/api/v1/catalogs/main/attachments/a.files/${encodeURIComponent(name)}`);
    assert.doesNotMatch(link.attrs.href, /[<>" ]/);
    const [image] = find(section, node => node.tag === 'img');
    assert.equal(image.attrs.alt, name);
    // The only elements are the ones the section builds.
    const tags = new Set(find(section, node => node.tag).map(node => node.tag));
    assert.deepEqual([...tags].sort(), ['a', 'div', 'figcaption', 'figure', 'img', 'span', 'svg']);
});

test('entries tolerate a list that is not one', () => {
    assert.deepEqual(attachmentEntries('main', null), []);
    assert.deepEqual(attachmentEntries('main', [null, { size: 1 }]), []);
});
