// My grants: the OAuth grants that let a client (a chat assistant, say)
// act as the signed-in person: those from consent signed in with the
// account, capped at the ceiling, and those from an admin's sign-in code.
// Each grant's drawer edits its catalogs and levels (within the ceiling for
// a grant from consent, narrowing only for one from an admin's code) and
// revokes it; the client is refused from its next
// request. Last active is when the grant's newest token was issued (each
// sign-in and refresh issues one); the server revokes a grant idle for
// oauth.idle_grant_revoke_after (30 days by default). The ceiling the cap
// notes compare with is the one /me/grants gives on this load, for the
// grants' catalogs only (never the whole ceiling, issue #736).
import { h, pill, fact } from '../core/dom.js';
import { api, enc } from '../core/api.js';
import { catalogLabel } from '../core/labels.js';
import { toast } from '../core/toast.js';
import { drawerTicket } from '../core/drawer.js';
import { pagedList } from '../core/paged.js';
import { when } from '../core/format.js';
import { requireSession } from '../core/shell.js';
import { listTable } from '../components/list-table.js';
import { confirmDialog } from '../components/confirm.js';
import { levelsCell } from '../components/levels.js';
import { grantCatalogsEditor } from '../components/grant-catalogs.js';

// Where a grant came from.
const ORIGIN = grant => grant.self_issued ? 'your consent' : "an admin's sign-in code";

// A grant's client, as the page names it.
const CLIENT = grant => grant.client_name ?? 'unknown client';

// The account's ceiling on the catalogs of its live self-issued grants,
// as the last GET /me/grants gave it ({catalog: level}).
let grantsCeiling = {};

const COLUMNS = [
    { key: 'client_name', label: 'Client', sort: grant => grant.client_name ?? '',
      render: grant => h('span', { class: 'key-name', dataset: { test: `my-grant-${grant.name}` } }, CLIENT(grant)) },
    { key: 'catalogs', label: 'Catalogs', render: grant => levelsCell(grant, grantsCeiling) },
    { key: 'default_catalog', label: 'Default', render: row => (row.default_catalog ? catalogLabel(row.default_catalog) : '-') },
    { key: 'self_issued', label: 'From', render: ORIGIN },
    { key: 'created_at', label: 'Approved', sort: grant => grant.created_at, render: grant => when(grant.created_at) },
    { key: 'last_activity', label: 'Last active', sort: grant => grant.last_activity ?? '',
      render: grant => h('span', { dataset: { test: `my-grant-active-${grant.name}` } }, when(grant.last_activity)) },
];

export async function render(main) {
    main.append(h('header', { class: 'page-head' },
        h('div', {},
            h('h1', {}, 'My grants'),
            h('p', { class: 'muted' }, 'OAuth clients you connected to your catalogs. Revoke one to disconnect it.'))));
    if (!requireSession(main, 'my-grants-denied')) return;
    const table = listTable(COLUMNS, [], { onRow: grant => showGrant(main, grant, load), empty: 'No OAuth grants.' });
    table.id = 'my-grants-table';
    // Revoked grants authenticate nothing; they stay in the admin's list.
    table.setFilter(grant => !grant.revoked_at);
    main.append(table);

    // The list a page at a time (core/paged.js): numbered first-page loads
    // (a slower older read never draws over a newer one, and none draws once
    // the page was left) and a Load more for the pages after.
    const grants = pagedList(main, {
        id: 'my-grants', noun: 'grants', key: row => row.id,
        // `ceiling` is the account's ceiling on this page's grants' catalogs
        // now, which the cap notes read; a continuation adds its own.
        read: async after => {
            const answer = await api.get(`/me/grants${after === null ? '' : `?${new URLSearchParams({ after })}`}`);
            return { rows: answer.grants, next: answer.next, ceiling: answer.ceiling ?? {} };
        },
        draw: (rows, page, replace) => {
            if (replace) grantsCeiling = {};
            Object.assign(grantsCeiling, page.ceiling);
            table.redraw(rows);
        },
    });
    const load = grants.load;
    main.append(grants.stale, grants.more);
    await load();
}

// The grant drawer asked for last, {id, ticket, main, reload}: what a settled
// write redraws or closes, whichever drawer started it (lessons.md).
let shownGrant = null;

// The drawer that shows grant `id` now, or null.
function drawerOf(id) {
    return shownGrant?.id === id && shownGrant.ticket.current() ? shownGrant : null;
}

// Per grant id, the order its edits settled in: `taken` is the last settle's
// sequence number, `drawn` the newest one drawn. It survives the drawer being
// closed and reopened, so an older edit whose list read answers late never
// draws its answer over a newer edit's.
const settles = new Map();

function showGrant(main, grant, reload, ticket = drawerTicket(main)) {
    shownGrant = { id: grant.id, ticket, main, reload };
    const revoke = h('button', {
        type: 'button', id: 'my-grant-revoke', class: 'danger',
        onclick: async () => {
            const ok = await confirmDialog({
                title: `Disconnect ${CLIENT(grant)}?`,
                message: 'The client is refused from its next request, and its tokens stop working. This cannot be undone.',
                action: 'Revoke',
            });
            if (!ok) return;
            try { await api.del(`/me/grants/${enc(grant.id)}`); } catch { return; /* toasted */ }
            toast(`Revoked the grant for ${CLIENT(grant)}.`, 'ok');
            // A drawer opened again meanwhile still offers Revoke: close that one.
            drawerOf(grant.id)?.ticket.close();
            if (main.isConnected) await reload();
        },
    }, 'Revoke');
    // Edits the grant's catalogs and levels; the client sees the change on
    // its next request. The drawer is drawn again from the server's answer.
    const editor = grantCatalogsEditor(grant, grantsCeiling, async updated => {
        const state = settles.get(grant.id) ?? { taken: 0, drawn: 0 };
        settles.set(grant.id, state);
        const seq = ++state.taken;
        if (main.isConnected) await reload();
        const view = drawerOf(grant.id);
        if (!view || seq < state.drawn) return;
        state.drawn = seq;
        showGrant(view.main, { ...grant, ...updated }, view.reload, view.ticket);
    });
    ticket.open(CLIENT(grant), 'OAuth grant',
        h('dl', { class: 'facts' },
            fact('Id', h('code', {}, grant.id)),
            fact('Catalogs', levelsCell(grant, grantsCeiling)),
            fact('Default', grant.default_catalog ? catalogLabel(grant.default_catalog) : '-'),
            fact('From', ORIGIN(grant)),
            fact('Approved', when(grant.created_at)),
            fact('Last active', when(grant.last_activity)),
            fact('State', pill('active', 'ok'))),
        h('section', {}, h('h3', {}, 'Catalogs'), editor.form),
        h('div', { class: 'drawer-actions' }, revoke));
    editor.start();
}
