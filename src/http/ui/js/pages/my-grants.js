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
//
// Remembered clients (issue #1521) lists the clients the consent page let back
// in without asking again (/me/consents). Forgetting one revokes every grant
// of yours for that client and shows the page at its next authorization.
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

// A remembered client's name, with its host when it has a name.
const REMEMBERED = consent => consent.client_name
    ? `${consent.client_name} (${consent.client_host})` : consent.client_host;

// What a consent lets the client reach, as "catalog (level)" text.
const REACH = consent => Object.entries(consent.catalogs)
    .map(([catalog, level]) => `${catalog} (${level})`).join(', ') || '-';

const CONSENT_COLUMNS = [
    { key: 'client', label: 'Client', sort: REMEMBERED,
      render: consent => h('span', { class: 'key-name', dataset: { test: `remembered-${consent.client_host}` } }, REMEMBERED(consent)) },
    { key: 'catalogs', label: 'Catalogs', render: REACH },
    { key: 'created_at', label: 'Approved', sort: consent => consent.created_at, render: consent => when(consent.created_at) },
    { key: 'last_used_at', label: 'Last used', sort: consent => consent.last_used_at, render: consent => when(consent.last_used_at) },
    { key: 'forget', label: '', render: consent => h('button', {
        type: 'button', class: 'danger small', dataset: { test: `forget-${consent.client_host}` },
        onclick: event => { event.stopPropagation(); forget(consent); },
    }, 'Forget') },
];

// The My grants page rendered last, {main, reload, reloadConsents}: where a
// write whose own page was left reads the lists again.
let livePage = null;

// Reads the grants list again after a write settled: through the page that
// started it while that page is on screen, else through the My grants page
// rendered since (the user left and came back mid-write), so its table agrees
// with the store. Nothing is read when no My grants page is on screen.
async function reloadList(main, reload) {
    if (main.isConnected) await reload();
    else if (livePage?.main.isConnected) await livePage.reload();
}

// Asks, then forgets `consent`: the server revokes the user's grants for the
// client and drops the consent. Redraws both lists of the My grants page on
// screen now, and reads nothing when there is none.
async function forget(consent) {
    const ok = await confirmDialog({
        title: `Forget ${REMEMBERED(consent)}?`,
        message: 'Every grant you gave this client is revoked and its tokens stop working. '
            + 'It must ask you again before it can connect. This cannot be undone.',
        action: 'Forget',
    });
    if (!ok) return;
    let answer;
    try { answer = await api.del(`/me/consents/${enc(consent.id)}`); } catch { return; /* toasted */ }
    toast(`Forgot ${REMEMBERED(consent)}; revoked ${answer?.grants ?? 0} grant(s).`, 'ok');
    // The page is looked at again before each read: the user can leave while
    // the first one is pending, and then no My grants page is on screen.
    if (!livePage?.main.isConnected) return;
    await livePage.reloadConsents();
    if (!livePage?.main.isConnected) return;
    await livePage.reload();
}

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

    const consentTable = listTable(CONSENT_COLUMNS, [], { empty: 'No remembered clients.' });
    consentTable.id = 'my-consents-table';
    main.append(h('section', { id: 'my-consents' },
        h('h2', {}, 'Remembered clients'),
        h('p', { class: 'muted' }, 'Clients you approved that may reconnect without asking again. '
            + 'Forget one to revoke its grants and see the consent page next time.'),
        consentTable));
    const reloadConsents = async () => {
        let answer;
        try { answer = await api.get('/me/consents'); } catch { return; /* toasted */ }
        if (main.isConnected) consentTable.redraw(answer.consents);
    };
    livePage = { main, reload: load, reloadConsents };
    await Promise.all([load(), reloadConsents()]);
}

// The grant drawer asked for last, {id, ticket, main, reload}: what a settled
// write redraws or closes, whichever drawer started it (lessons.md).
let shownGrant = null;

// The drawer that shows grant `id` now, or null.
function drawerOf(id) {
    return shownGrant?.id === id && shownGrant.ticket.current() ? shownGrant : null;
}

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
            await reloadList(main, reload);
        },
    }, 'Revoke');
    // Edits the grant's catalogs and levels; the client sees the change on
    // its next request. The drawer is drawn again from the server's answer.
    const editor = grantCatalogsEditor(grant, grantsCeiling, async updated => {
        await reloadList(main, reload);
        const view = drawerOf(grant.id);
        if (view) showGrant(view.main, { ...grant, ...updated }, view.reload, view.ticket);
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
