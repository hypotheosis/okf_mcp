// Tests of the console's Load more state machine (src/http/ui/js/core/paged.js,
// issue #1081), run in Node (`just test-worker`) with the fake DOM from
// tree-doubles/ (esm-hooks.mjs) and a `read` each test answers by hand, so a
// failed, overtaken or abandoned continuation can be ordered exactly. The
// browser journeys only follow Load more to a successful answer.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { consoleModule } from './page.mjs';

const { pagedList } = await consoleModule('core/paged.js', '?doubles');

const ticks = () => new Promise(resolve => setTimeout(resolve, 0));

/**
 * One list: every `read(after)` is recorded in `calls` with the promise the
 * test settles (`answer(i, page)`, `fail(i)`); `drawn` records each draw.
 */
function scene({ key = null } = {}) {
    const view = { isConnected: true };
    const calls = [];
    const drawn = [];
    const read = after => new Promise((resolve, reject) => {
        calls.push({ after, resolve, reject });
    });
    const list = pagedList(view, {
        id: 'k', noun: 'keys', read, key,
        draw: (rows, page, replace) => drawn.push({ rows: rows.slice(), page, replace }),
    });
    const answer = async (i, page) => { calls[i].resolve(page); await ticks(); };
    const fail = async (i) => { calls[i].reject(new Error('refused')); await ticks(); };
    // A click on the Load more button, as the page wires it.
    const click = () => list.more.attrs.onclick();
    return { view, calls, drawn, list, answer, fail, click };
}

/** A first page of `rows` continued by `next`, loaded and answered. */
async function loaded(s, rows, next) {
    s.list.load();
    await s.answer(s.calls.length - 1, { rows, next });
}

test('a failed continuation keeps the rows and their cursor, and a retry sends it again', async () => {
    const s = scene();
    await loaded(s, ['a', 'b'], 'A');
    assert.equal(s.list.more.hidden, false);
    assert.equal(s.list.stale.hidden, true);

    s.click();
    assert.equal(s.calls[1].after, 'A');
    assert.equal(s.list.more.hidden, true, 'Load more is hidden while its page is pending');
    s.click();
    assert.equal(s.calls.length, 2, 'a second click while pending sends nothing');

    await s.fail(1);
    assert.equal(s.drawn.length, 1, 'a failed continuation draws nothing');
    assert.deepEqual(s.drawn[0].rows, ['a', 'b']);
    assert.equal(s.list.hasMore(), true);
    assert.equal(s.list.more.hidden, false, 'the rows keep their Load more');
    assert.equal(s.list.stale.hidden, false, 'the rows are marked possibly out of date');

    s.click();
    assert.equal(s.calls.length, 3);
    assert.equal(s.calls[2].after, 'A', 'the retry continues from the same cursor');
    await s.answer(2, { rows: ['c'] });
    assert.equal(s.drawn.length, 2);
    assert.deepEqual(s.drawn[1].rows, ['a', 'b', 'c']);
    assert.equal(s.drawn[1].replace, false);
    assert.equal(s.list.stale.hidden, true, 'a continuation that answers clears the note');
    assert.equal(s.list.hasMore(), false);
    assert.equal(s.list.more.hidden, true, 'no Load more after the last page');
});

test('a continuation overtaken by a newer first page neither appends nor moves the cursor', async () => {
    const s = scene();
    await loaded(s, ['a', 'b'], 'A');
    s.click();                                   // calls[1]: the continuation from A
    s.list.load();                               // calls[2]: a newer first page
    assert.equal(s.list.more.hidden, true);
    await s.answer(2, { rows: ['x', 'y'], next: 'B' });
    assert.deepEqual(s.drawn.at(-1).rows, ['x', 'y']);
    assert.equal(s.list.more.hidden, false, 'the new rows have their Load more');

    await s.answer(1, { rows: ['c'], next: 'C' });
    assert.equal(s.drawn.length, 2, 'the old continuation draws nothing');
    s.click();
    assert.equal(s.calls[3].after, 'B', 'the cursor is still the new first page\'s');
    await s.answer(3, { rows: ['z'] });
    assert.deepEqual(s.drawn.at(-1).rows, ['x', 'y', 'z']);
});

test('an overtaken continuation that fails leaves the newer rows unmarked', async () => {
    const s = scene();
    await loaded(s, ['a'], 'A');
    s.click();
    s.list.load();
    await s.answer(2, { rows: ['x'], next: 'B' });
    await s.fail(1);
    assert.equal(s.list.stale.hidden, true);
    assert.equal(s.list.more.hidden, false);
    s.click();
    assert.equal(s.calls[3].after, 'B');
});

test('a continuation that answers after the page was left is ignored', async () => {
    const s = scene();
    await loaded(s, ['a'], 'A');
    s.click();
    s.view.isConnected = false;
    await s.answer(1, { rows: ['b'], next: 'B' });
    assert.equal(s.drawn.length, 1, 'nothing is drawn once the page was left');
    assert.equal(s.list.hasMore(), true);
    assert.equal(s.list.more.hidden, true, 'the button stays as the pending read left it');
});

test('a continuation that fails after the page was left marks nothing', async () => {
    const s = scene();
    await loaded(s, ['a'], 'A');
    s.click();
    s.view.isConnected = false;
    await s.fail(1);
    assert.equal(s.list.stale.hidden, true);
});

test('a first page that answers after the page was left is ignored', async () => {
    const s = scene();
    s.list.load();
    s.view.isConnected = false;
    await s.answer(0, { rows: ['a'], next: 'A' });
    assert.equal(s.drawn.length, 0);
    assert.equal(s.list.hasMore(), false);
});

test('a failed newer first page keeps the drawn rows, their cursor and a stale note', async () => {
    const s = scene();
    await loaded(s, ['a'], 'A');
    s.list.load();
    assert.equal(s.list.more.hidden, true, 'Load more is hidden while a newer load is pending');
    await s.fail(1);
    assert.equal(s.drawn.length, 1);
    assert.equal(s.list.stale.hidden, false);
    assert.equal(s.list.more.hidden, false);
    s.click();
    assert.equal(s.calls[2].after, 'A');
});

test('a row already held is not appended again', async () => {
    const s = scene({ key: row => row.id });
    await loaded(s, [{ id: 1 }, { id: 2 }], 'A');
    s.click();
    await s.answer(1, { rows: [{ id: 2 }, { id: 3 }] });
    assert.deepEqual(s.drawn.at(-1).rows.map(row => row.id), [1, 2, 3]);
});
