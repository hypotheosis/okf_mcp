// The Catalogs editor in a grant's drawer (issue #267): PUT
// /me/grants/{id}/catalogs sets the grant's catalogs and each one's level
// as one write, and the grant's tokens see it on their next request.
//
// A grant from the user's own consent may gain catalogs and change levels,
// within the ceiling: its rows are the ceiling's, a page at a time (the
// same Find box and Load more as the New key form), with the grant's
// current catalogs ticked. A grant from an admin's sign-in code may only be
// narrowed: its rows are its own catalogs, each with the levels up to the
// one it has. What is ticked is kept in `chosen` (catalog to level), not in
// the rows, so it stays across finds and pages. The server decides (409 for
// a widening, 422 above the ceiling) and its reason is toasted; the form
// stays filled.
import { h, fill } from '../core/dom.js';
import { api, enc } from '../core/api.js';
import { catalogLabel } from '../core/labels.js';
import { toast } from '../core/toast.js';
import { ceilingPager } from './ceiling.js';
import { guard, once } from '../core/pending.js';

const LEVELS = ['read', 'write'];

// The levels up to and including `access`.
function levelsUpTo(access) {
    return LEVELS.slice(0, LEVELS.indexOf(access) + 1);
}

// The editor for `grant` (a KeyView), with the account's `ceiling` on the
// grants' catalogs ({catalog: level}). `saved(updated)` runs after the
// server accepted the change.
export function grantCatalogsEditor(grant, ceiling, saved) {
    const chosen = new Map();
    for (const [catalog, access] of Object.entries(grant.catalog_access ?? {})) {
        const cap = grant.self_issued ? ceiling[catalog] : access;
        // A catalog the ceiling no longer reaches cannot be kept: it is
        // left unticked, and saving removes it.
        if (!cap) continue;
        chosen.set(catalog, LEVELS.indexOf(access) <= LEVELS.indexOf(cap) ? access : cap);
    }
    const rows = h('div', { id: 'my-grant-catalogs' });
    const summary = h('p', { id: 'my-grant-chosen', class: 'muted small' });

    function showChosen() {
        const names = [...chosen.keys()].sort();
        summary.textContent = names.length
            ? `Will have: ${names.map(name => `${catalogLabel(name)} (${chosen.get(name)})`).join(', ')}`
            : 'No catalog chosen: revoke the grant instead.';
    }

    function row(catalog, access) {
        const box = h('input', { type: 'checkbox', name: 'catalog', value: catalog, checked: chosen.has(catalog) });
        const level = h('select', { name: `level-${catalog}`, 'aria-label': `Access to ${catalogLabel(catalog)}` },
            levelsUpTo(access).map(option => h('option', { value: option }, option)));
        if (chosen.has(catalog)) {
            if (!levelsUpTo(access).includes(chosen.get(catalog))) chosen.set(catalog, access);
            level.value = chosen.get(catalog);
        } else {
            level.value = access;
        }
        const update = () => {
            if (box.checked) chosen.set(catalog, level.value);
            else chosen.delete(catalog);
            showChosen();
        };
        box.addEventListener('change', update);
        level.addEventListener('change', () => { if (box.checked) update(); });
        return h('div', { class: 'inline-form', dataset: { test: `my-grant-catalog-${catalog}` } },
            h('label', {}, box, ' ', h('span', {}, catalogLabel(catalog))), level);
    }

    const key = `my-grant:${grant.id}:catalogs`;
    const submit = guard(h('button', { type: 'submit', id: 'my-grant-save' }, 'Save catalogs'), key);
    const parts = [];
    let pager = null;
    if (grant.self_issued) {
        pager = ceilingPager({ id: 'my-grant-ceiling', draw: (entries, prefix) => {
            fill(rows, entries.length
                ? entries.map(entry => row(entry.catalog, entry.access))
                : h('p', { class: 'muted' }, prefix ? `No catalog of yours starts with ${prefix}.` : 'Your account reaches no catalog yet.'));
            showChosen();
        } });
        parts.push(h('label', { class: 'small' }, 'Find ', pager.find), rows, pager.footer);
    } else {
        // An admin's code is the upper bound: only its own catalogs, each
        // at no more than it has.
        fill(rows, Object.entries(grant.catalog_access ?? {}).map(([catalog, access]) => row(catalog, access)));
        parts.push(rows);
    }
    const form = h('form', { id: 'my-grant-form' },
        h('fieldset', {},
            h('legend', {}, grant.self_issued
                ? 'Catalogs, each read or write within your ceiling'
                : "Narrow this grant: an admin's sign-in code made it, so it can only lose catalogs or levels"),
            ...parts, summary),
        submit);
    showChosen();
    form.addEventListener('submit', event => {
        event.preventDefault();
        once(key, async () => {
            const catalogs = [...chosen].map(([catalog, access]) => ({ catalog, access }));
            if (!catalogs.length) {
                toast('Choose at least one catalog, or revoke the grant.', 'error');
                return;
            }
            let updated;
            try {
                updated = await api.put(`/me/grants/${enc(grant.id)}/catalogs`, { catalogs });
            } catch { return; /* toasted: the 409 or 422 says why; the form stays filled */ }
            toast('Saved. The client sees it on its next request.', 'ok');
            await saved(updated);
        });
    });
    return { form, start: () => (pager ? pager.start() : undefined) };
}
