// My keys: the API keys that belong to the signed-in person. New key picks
// catalogs and read or write for each, all within the account's ceiling
// (found a page at a time with a Find box, components/ceiling.js: never
// the whole ceiling, issue #736; ticks stay across finds),
// and an expiry no longer than the longest allowed; the secret is shown
// once. Each key's drawer renames or revokes it. Keys an admin made for
// this user are listed too, uncapped. The server enforces the ceiling, the
// key limit and the lifetime limit (422, naming the limit); this page only
// offers what fits. Each drawer keeps the drawerTicket it was asked for, as
// on the API keys page, and a write that settles draws its outcome in the
// drawer that shows its key now (`shownKey`), which is a new one when the
// drawer was closed and opened again while the write ran.
import { h, pill, fact, fill } from '../core/dom.js';
import { api, enc } from '../core/api.js';
import { catalogLabel } from '../core/labels.js';
import { toast } from '../core/toast.js';
import { drawerTicket } from '../core/drawer.js';
import { pagedList } from '../core/paged.js';
import { count, when } from '../core/format.js';
import { freshAccount, requireSession } from '../core/shell.js';
import { listTable } from '../components/list-table.js';
import { confirmDialog } from '../components/confirm.js';
import { showOnce } from '../components/secret.js';
import { levelsCell } from '../components/levels.js';
import { ceilingPager } from '../components/ceiling.js';
import { guard, once } from '../core/pending.js';

const LEVELS = ['read', 'write'];
const STATE_KIND = { active: 'ok', expired: 'muted', revoked: 'error' };
// Expiry choices: [the select's value, label, seconds].
const EXPIRIES = [
    ['7d', '7 days', 604800],
    ['30d', '30 days', 2592000],
    ['90d', '90 days', 7776000],
    ['365d', '1 year', 31536000],
];
// The select's value for "the longest allowed": sent as no expiry, which
// the server turns into the `max_key_lifetime` limit itself.
const LONGEST = 'longest';

// A KeyView's state: revoked, expired (by its `expires_at`), or active.
function keyState(key) {
    if (key.revoked_at) return 'revoked';
    if (key.expires_at && Date.parse(key.expires_at) <= Date.now()) return 'expired';
    return 'active';
}

// The account's ceiling on the catalogs of its live self-issued keys, as
// the last GET /me/keys gave it ({catalog: level}): what the cap notes
// compare with.
let keysCeiling = {};

// The key drawer shown last: {id, key, ticket, main, reload}, `key` as it
// was drawn. A write redraws it only while `ticket.current()`.
let shownKey = null;

// Per key id, the renames numbering every drawer of that key shares:
// {latest, key, revoked}. `latest` counts renames and refusals drawn, so an
// older rename knows a newer one settled even across a close and reopen; `key`
// is the key a settled rename left until its list read answers, which a
// refusal redraws from meanwhile; `revoked`: a settled revoke, never undone.
const keyRenames = new Map();

// The My keys page rendered last, {main, reload}: where a write whose own
// page was left reads the list again (`reloadList`).
let livePage = null;

// Reads the list again after a write settled: through the page that started
// it while that page is on screen, else through the My keys page rendered
// since (the user left and came back mid-write), so its table agrees with
// the drawer the outcome is drawn in. Nothing is read when no My keys page
// is on screen.
async function reloadList(main, reload) {
    if (main.isConnected) await reload();
    else if (livePage?.main.isConnected) await livePage.reload();
}

// The drawer that shows key `id` now, or null when none does.
function drawerOf(id) {
    return shownKey?.id === id && shownKey.ticket.current() ? shownKey : null;
}

const COLUMNS = [
    { key: 'name', label: 'Name', sort: key => key.name,
      render: key => h('span', { class: 'key-name', dataset: { test: `my-key-${key.name}` } }, key.name) },
    { key: 'catalogs', label: 'Catalogs', render: key => levelsCell(key, keysCeiling) },
    { key: 'default_catalog', label: 'Default', render: row => (row.default_catalog ? catalogLabel(row.default_catalog) : '-') },
    { key: 'created_at', label: 'Created', sort: key => key.created_at, render: key => when(key.created_at) },
    { key: 'expires_at', label: 'Expires', sort: key => key.expires_at ?? '9999',
      render: key => key.expires_at ? when(key.expires_at) : 'never' },
    { key: 'state', label: 'State', sort: keyState,
      render: key => h('span', { dataset: { test: `my-key-state-${key.name}` } }, pill(keyState(key), STATE_KIND[keyState(key)])) },
];

export async function render(main) {
    const head = h('header', { class: 'page-head' },
        h('div', {},
            h('h1', {}, 'My keys'),
            h('p', { class: 'muted' },
                'API keys that belong to you. Keys you create stay within your ceiling; a secret is shown once, when its key is created.')));
    main.append(head);
    if (!requireSession(main, 'my-keys-denied')) return;
    const create = h('button', { type: 'button', id: 'my-key-new', disabled: true }, 'New key');
    const note = h('p', { id: 'my-keys-note', class: 'muted small' });
    const showOld = h('input', { type: 'checkbox', id: 'my-keys-show-old' });
    const table = listTable(COLUMNS, [], { onRow: key => showKey(main, key, load), empty: 'You have no keys yet.' });
    table.id = 'my-keys-table';
    const applyFilter = () => table.setFilter(showOld.checked ? null : key => keyState(key) === 'active');
    showOld.addEventListener('change', applyFilter);
    applyFilter();
    head.append(h('div', { class: 'actions' }, create));
    main.append(note, h('label', { class: 'small muted' }, showOld, ' Show revoked and expired keys'), table);
    let account = null;
    create.addEventListener('click', () => newKey(main, account, load));

    // The list a page at a time (core/paged.js): numbered first-page loads
    // (a slower older read never draws over a newer one, and none draws once
    // the page was left) and a Load more for the pages after.
    const keys = pagedList(main, {
        id: 'my-keys', noun: 'keys', key: row => row.id,
        read: async after => {
            // /me/keys' `ceiling` is the account's ceiling on this page's
            // keys' catalogs now, for the cap notes; /me's `ceiling_access`
            // says whether the ceiling reaches anything. The account is read
            // with the first page only.
            const query = after === null ? '' : `?${new URLSearchParams({ after })}`;
            const [fresh, answer] = await Promise.all([
                after === null ? freshAccount() : Promise.resolve(null), api.get(`/me/keys${query}`)]);
            return { rows: answer.keys, next: answer.next, ceiling: answer.ceiling ?? {}, fresh };
        },
        draw: (rows, page, replace) => {
            // Only a first page sets the snapshot the New key form uses and
            // starts the ceiling over; a continuation adds its keys' catalogs.
            if (replace) {
                account = page.fresh;
                keysCeiling = {};
            }
            Object.assign(keysCeiling, page.ceiling);
            table.redraw(rows);
            // What `max_keys_per_user` counts: live self-issued keys. While
            // more keys follow, the count is of the keys loaded so far, a
            // lower bound the blocker may still rely on.
            const live = rows.filter(key => key.self_issued && keyState(key) === 'active').length;
            const partial = keys.hasMore();
            const reason = createBlocker(account, live);
            create.disabled = !!reason;
            note.textContent = reason
                || `${partial ? 'At least ' : ''}${live} of ${account.limits.max_keys_per_user} keys in use${partial ? '; load more keys to count the rest' : ''}.`;
        },
    });
    const load = keys.load;
    livePage = { main, reload: load };
    main.append(keys.stale, keys.more);
    await load();
}

// Why New key is unavailable, or '' when it is not.
function createBlocker({ ceiling_access: ceilingAccess, limits }, live) {
    if (ceilingAccess === null) {
        return 'Your account reaches no catalog yet, so a key could reach nothing. Ask an admin for access.';
    }
    if (live >= limits.max_keys_per_user) {
        return `You have ${count(live, 'live key')}, the most allowed. Revoke one first.`;
    }
    return '';
}

// The levels up to and including `access` (the ceiling's on a catalog).
function levelsUpTo(access) {
    return LEVELS.slice(0, LEVELS.indexOf(access) + 1);
}

// A lifetime in seconds, in words.
function lifetime(secs) {
    return secs % 86400 === 0 ? count(secs / 86400, 'day') : count(Math.round(secs / 3600), 'hour');
}

// The Expires options: "Never" and every choice when there is no limit;
// otherwise the choices within it, plus the limit itself (preselected),
// so the longest allowed is always on offer.
function expiryOptions({ max_key_lifetime_secs: longestSecs }) {
    if (longestSecs === null) {
        return [h('option', { value: '', selected: true }, 'Never'),
            ...EXPIRIES.map(([value, label]) => h('option', { value }, label))];
    }
    const fitting = EXPIRIES.filter(([, , secs]) => secs < longestSecs);
    return [...fitting.map(([value, label]) => h('option', { value }, label)),
        h('option', { value: LONGEST, selected: true }, `${lifetime(longestSecs)} (the longest allowed)`)];
}

// The body's `expires_at` (RFC 3339) for a choice, or null for "Never" and
// "the longest allowed" (the server then applies the limit, if any).
function expiresAt(choice) {
    const entry = EXPIRIES.find(([value]) => value === choice);
    return entry ? new Date(Date.now() + entry[2] * 1000).toISOString() : null;
}

// The create form, in the drawer: the ceiling a page at a time (a Find box
// and Load more), one row per catalog, each a checkbox and a level select
// offering no more than the ceiling. What is ticked is kept in `chosen`
// (catalog to level), not in the rows, so it stays across finds and pages;
// the Default catalog offers the chosen ones. The create is one pending
// write (core/pending.js).
function newKey(main, account, reload) {
    if (!account) return;
    const ticket = drawerTicket(main);
    const chosen = new Map();
    const rows = h('div', { id: 'my-key-catalogs' });
    const summary = h('p', { id: 'my-key-chosen', class: 'muted small' });
    const defaultSelect = h('select', { name: 'default_catalog', id: 'my-key-default' });

    // The chosen catalogs, in words, and the Default options: kept when
    // still chosen.
    function showChosen() {
        const names = [...chosen.keys()].sort();
        summary.textContent = names.length
            ? `Chosen: ${names.map(name => `${catalogLabel(name)} (${chosen.get(name)})`).join(', ')}`
            : 'No catalog chosen yet.';
        const current = defaultSelect.value;
        defaultSelect.replaceChildren(h('option', { value: '' }, 'None'),
            ...names.map(name => h('option', { value: name }, catalogLabel(name))));
        defaultSelect.value = chosen.has(current) ? current : '';
    }

    function row({ catalog, access }) {
        const box = h('input', { type: 'checkbox', name: 'catalog', value: catalog, checked: chosen.has(catalog) });
        const level = h('select', { name: `level-${catalog}`, 'aria-label': `Access to ${catalogLabel(catalog)}` },
            levelsUpTo(access).map(option => h('option', { value: option }, option)));
        // A level chosen earlier. One the ceiling no longer allows (lowered
        // since it was ticked) is lowered to the most it allows now, in
        // `chosen` too, so Create sends what the select shows; the draw
        // below shows the change in the summary.
        if (chosen.has(catalog)) {
            if (!levelsUpTo(access).includes(chosen.get(catalog))) chosen.set(catalog, access);
            level.value = chosen.get(catalog);
        }
        const update = () => {
            if (box.checked) chosen.set(catalog, level.value);
            else chosen.delete(catalog);
            showChosen();
        };
        box.addEventListener('change', update);
        level.addEventListener('change', () => { if (box.checked) update(); });
        return h('div', { class: 'inline-form', dataset: { test: `my-key-catalog-${catalog}` } },
            h('label', {}, box, ' ', h('span', {}, catalogLabel(catalog))), level);
    }

    const pager = ceilingPager({ id: 'my-key-ceiling', draw: (entries, prefix) => {
        fill(rows, entries.length
            ? entries.map(row)
            : h('p', { class: 'muted' }, prefix ? `No catalog of yours starts with ${prefix}.` : 'Your account reaches no catalog yet.'));
        // `row` may have lowered a chosen level to the ceiling's now.
        showChosen();
    } });
    const key = 'my-key:create';
    const submit = guard(h('button', { type: 'submit', id: 'my-key-create' }, 'Create key'), key);
    const form = h('form', { id: 'my-key-form' },
        h('label', {}, 'Name',
            h('input', { name: 'name', required: true, autocomplete: 'off', placeholder: 'letters, digits, . _ -' })),
        h('fieldset', {}, h('legend', {}, 'Catalogs, each read or write within your ceiling'),
            h('label', { class: 'small' }, 'Find ', pager.find), rows, pager.footer, summary),
        h('label', {}, 'Default catalog', defaultSelect),
        h('label', {}, 'Expires', h('select', { name: 'expires_in' }, expiryOptions(account.limits))),
        submit);
    showChosen();
    form.addEventListener('submit', event => {
        event.preventDefault();
        once(key, () => create());
    });

    async function create() {
        const data = new FormData(form);
        const catalogs = [...chosen].map(([catalog, access]) => ({ catalog, access }));
        const defaultCatalog = defaultSelect.value || null;
        if (!catalogs.length) {
            toast('Choose at least one catalog.', 'error');
            return;
        }
        let created;
        try {
            // POST /me/keys' body: {name, catalogs, default_catalog, actor, expires_at}.
            created = await api.post('/me/keys', {
                name: String(data.get('name') ?? '').trim(),
                catalogs,
                default_catalog: defaultCatalog,
                expires_at: expiresAt(String(data.get('expires_in') ?? '')),
            });
        } catch { return; /* toasted: the 422 says which limit; the form stays filled */ }
        // The secret is shown even after navigating away: it exists only now.
        ticket.close();
        showOnce({
            prefix: 'my-key',
            title: `Key ${created.key.name} created`,
            warning: 'Copy this key now. It is not stored anywhere and cannot be shown again.',
            secret: created.secret,
        });
        await reloadList(main, reload);
    }
    ticket.open('New key', 'The secret is shown once, right after creation.', form);
    pager.start();
}

// One key's drawer: its facts, then Rename and Revoke while it is active.
// `ticket` is the drawer's claim; a re-render passes the one the drawer
// showing the key now was opened with. `refusal` is the last refused write,
// {area: 'rename' | 'revoke', reason, typed}: its reason stays in the drawer
// under that write's control until the next one. Each write is a control of
// a stable key (`mykey:<id>:rename` and `mykey:<id>:revoke`,
// core/pending.js), so a drawer closed and opened again while it runs is
// drawn disabled too, and a second start sends nothing. When the write
// settles, its outcome (the renamed key, the refusal's reason, or the revoke
// closing the drawer) goes to whichever drawer shows the key then
// (`drawerOf`), not only the one it started in.
function showKey(main, key, reload, ticket = drawerTicket(main), refusal = null) {
    shownKey = { id: key.id, key, ticket, main, reload };
    if (!keyRenames.has(key.id)) keyRenames.set(key.id, { latest: 0, key: null, revoked: false });
    const renames = keyRenames.get(key.id);
    const base = `/me/keys/${enc(key.id)}`;
    const state = keyState(key);
    const facts = h('dl', { class: 'facts' },
        fact('Id', h('code', {}, key.id)),
        fact('Actor', h('code', {}, key.actor)),
        fact('Catalogs', levelsCell(key, keysCeiling)),
        fact('Default', key.default_catalog ? catalogLabel(key.default_catalog) : '-'),
        fact('Made by', key.self_issued ? 'you' : 'an admin (not capped by your ceiling)'),
        fact('Created', when(key.created_at)),
        fact('Expires', key.expires_at ? when(key.expires_at) : 'never'),
        fact('State', pill(state, STATE_KIND[state])),
        key.revoked_at ? fact('Revoked', when(key.revoked_at)) : null);
    if (state !== 'active') {
        ticket.open(key.name, `${state} key`, facts);
        return;
    }
    // A refused write keeps its reason in the drawer, drawn again from the
    // key as it was (a refusal changed nothing); the toast alone would go.
    // The redraw takes a number like a settled rename's, so an older rename's
    // late list read, which would draw the drawer without the reason and the
    // typed name, finds a newer number and draws nothing.
    const refused = (area, error, typed = null) => {
        const view = drawerOf(key.id);
        if (!view) return;
        renames.latest += 1;
        showKey(view.main, renames.key ?? view.key, view.reload, view.ticket, { area, reason: error.message, typed });
    };
    const shown = area => (refusal?.area === area
        ? h('p', { id: `my-key-${area}-error`, class: 'error small', role: 'alert' }, refusal.reason) : null);
    const renameKey = `mykey:${key.id}:rename`;
    const revokeKey = `mykey:${key.id}:revoke`;
    const name = guard(h('input', { name: 'name', value: refusal?.typed ?? key.name, required: true, autocomplete: 'off', 'aria-label': 'New name' }), renameKey);
    const rename = h('form', { id: 'my-key-rename-form', class: 'inline-form' },
        name, guard(h('button', { type: 'submit' }, 'Rename'), renameKey));
    rename.addEventListener('submit', async event => {
        event.preventDefault();
        // Only the PATCH is the guarded write: the list read after it is not,
        // so a newer rename may start while an older one's read is out.
        const updated = await once(renameKey, async () => {
            try { return await api.patch(base, { name: name.value.trim() }); } catch (error) { refused('rename', error, name.value); return null; /* toasted */ }
        });
        if (!updated) return;
        // Numbered as the write settles, before the list is read again: an
        // older rename whose list read answers late never redraws the
        // drawer over a newer one.
        const mine = ++renames.latest;
        // A rename the server took before a revoke can answer after it: its
        // key is active as it was then, so it is neither kept nor drawn.
        if (!renames.revoked) renames.key = updated;
        toast(`Renamed ${key.name} to ${updated.name}.`, 'ok');
        await reloadList(main, reload);
        // The list read has answered, so the rows hold this rename now: its
        // snapshot is dropped, lest a later refusal redraw it over a newer
        // key (one renamed elsewhere since). A newer rename's stays.
        if (renames.key === updated) renames.key = null;
        const view = drawerOf(key.id);
        if (mine === renames.latest && !renames.revoked && view) showKey(view.main, updated, view.reload, view.ticket);
    });
    const revoke = guard(h('button', {
        type: 'button', id: 'my-key-revoke', class: 'danger',
        onclick: async () => {
            const ok = await confirmDialog({
                title: `Revoke ${key.name}?`,
                message: 'Anything using this key is refused from its next request. This cannot be undone.',
                action: 'Revoke',
            });
            if (!ok) return;
            // DELETE /me/keys/{id} revokes (the row stays, revoked).
            const revoked = await once(revokeKey, async () => {
                try { await api.del(base); return true; } catch (error) { refused('revoke', error); return false; /* toasted */ }
            });
            if (!revoked) return;
            toast(`Revoked ${key.name}.`, 'ok');
            // A rename whose list read is still out holds the key as it was
            // before the revoke: a newer number and no cached key keep it
            // from drawing that active key over the revoked one.
            renames.latest += 1;
            renames.key = null;
            renames.revoked = true;
            // A drawer opened again meanwhile still offers Revoke: close it.
            drawerOf(key.id)?.ticket.close();
            await reloadList(main, reload);
        },
    }, 'Revoke'), revokeKey);
    ticket.open(key.name, 'Your key', facts,
        h('section', {}, h('h3', {}, 'Name'), rename, shown('rename')),
        h('div', { class: 'drawer-actions' }, revoke, shown('revoke')));
}
