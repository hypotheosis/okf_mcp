// One list read a page at a time, with a Load more button (issue #1081).
//
// The server answers a listing one page, with `next` while more follow. This
// keeps the rows drawn and the cursor that continues them, as the catalogs
// page does: only a first page that draws replaces both, and only a
// continuation that appends advances the cursor; a failed or overtaken read
// leaves them as they are, so the rows on screen keep their Load more (a
// pending read only hides the button). First-page loads are numbered, so a
// slower older load never draws over a newer one, and none draws once the
// page was left.
//
// `pagedList(view, { id, noun, read, draw, key })`
//   view  the page's container (a read that ends after it left draws nothing)
//   id    the prefix of the button's `#<id>-more` and the note's `#<id>-stale`
//   noun  what the rows are, for the stale note ("keys")
//   read  async (after) => { rows, next?, ...rest }: one page; `after` is the
//         cursor, null for the first page. A failure is already toasted.
//   draw  (rows, page, replace) => void: draws every row held after a page
//         was taken; `replace` is true for a first page, false for a
//         continuation; `page` is that page's answer.
//   key   optional row => identity: a row already held is not added again (a
//         rename between pages can show a key twice).
// Returns { more, stale, load, loadMore, hasMore }: the button and the note to
// place, `load()` for a first page (the page's own reload), and whether rows
// follow the ones held.
import { h } from './dom.js';

export function pagedList(view, { id, noun, read, draw, key = null }) {
    let rows = [];
    let cursor = null;
    let loads = 0;           // the number of the newest first-page load
    let answered = 0;        // the number of the newest load that answered
    let continuing = null;   // the load whose rows a continuation is pending for
    let loadFailed = false;  // the newest load failed over the rows drawn
    let moreFailed = false;  // the last continuation of the rows drawn failed
    const more = h('button', { type: 'button', id: `${id}-more`, class: 'secondary', hidden: true,
                               onclick: () => loadMore() }, 'Load more');
    const stale = h('p', { id: `${id}-stale`, class: 'error small', role: 'status', hidden: true },
        `The ${noun} below may be out of date.`);

    // Load more shows while the rows drawn have a cursor and nothing is
    // pending: no newer load (whose rows would replace them) and no
    // continuation of these rows (a second click would append it twice).
    function show() {
        more.hidden = cursor === null || answered !== loads || continuing === loads;
        stale.hidden = !((loadFailed || moreFailed) && rows.length);
    }

    async function load() {
        const mine = ++loads;
        show();
        let page;
        try {
            page = await read(null);
        } catch {
            // Toasted. The rows drawn keep their cursor, marked out of date.
            if (mine !== loads || !view.isConnected) return;
            answered = mine;
            loadFailed = true;
            show();
            return;
        }
        if (mine !== loads || !view.isConnected) return;   // overtaken
        rows = page.rows;
        cursor = page.next ?? null;
        answered = mine;
        continuing = null;
        loadFailed = false;
        moreFailed = false;
        draw(rows, page, true);
        show();
    }

    // The page after the rows drawn. It appends only while no newer load
    // started and the cursor is still the one it was asked from.
    async function loadMore() {
        const mine = loads;
        const from = cursor;
        if (from === null || answered !== mine || continuing === mine) return;
        continuing = mine;
        show();
        let page;
        try {
            page = await read(from);
        } catch {
            if (mine !== loads || !view.isConnected) return;
            continuing = null;
            moreFailed = true;
            show();
            return;
        }
        if (mine !== loads || !view.isConnected) return;
        continuing = null;
        const held = key ? new Set(rows.map(key)) : null;
        rows = rows.concat(held ? page.rows.filter(row => !held.has(key(row))) : page.rows);
        cursor = page.next ?? null;
        moreFailed = false;
        draw(rows, page, false);
        show();
    }

    return { more, stale, load, loadMore, hasMore: () => cursor !== null };
}
