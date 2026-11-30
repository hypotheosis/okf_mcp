// Stores (admin): every catalog store (name, where it is, how its
// credential is found, when it was added, whether it is the default, the
// teams pinned to it and how many catalogs it holds), Add store, Set
// default, and Pin / Unpin a team. Any admin reads it; changing anything
// needs an admin that reaches every catalog, as Settings and Teams do, and
// for any other the controls render disabled. The Add form is disabled too
// while the server's `separate_stores` setting is off (issue #1232), with a
// note that says so and where to turn it on; it gates only adding a store:
// the stores listed keep working, and so do Set default and Pin. The server enforces every
// rule; this page only explains what cannot work.
//
// No credential ever reaches this page. The API sends a store's credential
// reference (a variable name, a secret ARN or an IAM identity), never the
// credential, and the Add form asks for that reference only. A refused
// connection check names no host, port or credential (the server's own
// message is drawn as it is).
//
// Every value shown comes from the server's latest answer: each write is
// followed by a fresh read. All writes share one pending key
// (core/pending.js), so while one runs every write control and every field
// of the Add form stays disabled, even across a redraw, and none starts
// twice (Refresh only reads, and stays usable). A refusal's reason
// stays beside what it refused until the next success of that kind. When
// the read after a write fails, the table is drawn again from the last
// answers and marked as possibly out of date, so the reason still shows and
// every control can be tried again.
import { latest } from '../core/latest.js';
import { h, pill, fill } from '../core/dom.js';
import { api, enc } from '../core/api.js';
import { store } from '../core/store.js';
import { toast } from '../core/toast.js';
import { ago, count } from '../core/format.js';
import { canAdministerPeople } from '../core/shell.js';
import { guard, once, recheck } from '../core/pending.js';
import { listTable } from '../components/list-table.js';
import { picker, rowsOf, teamKindText } from '../components/picker.js';

// The key of every write on this page.
const WRITE = 'stores:write';
const NEEDS_EVERY_CATALOG = 'Changing stores needs an admin key that reaches every catalog.';
// What each credential kind's reference names.
const REFERENCE = {
    env: 'The name of an environment variable that holds the password. Set it on every replica.',
    'secrets-manager': 'The secret\'s ARN. The secret holds JSON with "username" and "password".',
    iam: 'The database user the server signs an IAM token for.',
};

export async function render(main) {
    if (!store.can('admin')) {
        main.append(h('h1', {}, 'Stores'),
            h('p', { class: 'muted', id: 'stores-denied' }, 'Stores need an admin key.'));
        return;
    }
    const manager = canAdministerPeople();
    // The last answers drawn, kept for a redraw after a failed read.
    let storeRows = [];
    let teamRows = [];
    // The server's `separate_stores` setting, from the last stores read.
    // Unknown until the first read, so the Add form starts disabled.
    let separateStores = false;
    // The last refusal of a change to a store or a pin, and of an Add.
    let refusal = null;
    let addRefusal = null;
    // Each read takes a ticket; only the newest draws.
    const reads = latest(main);

    const refusalNote = (text, id) => h('p', { class: 'error small', role: 'alert', id, hidden: !text }, text);
    const actionError = h('div', { id: 'stores-action-error' });
    const stale = h('p', { id: 'stores-stale', class: 'error small', role: 'status', hidden: true },
        'Could not read the stores again, so what is shown may be out of date.');

    // The write, unless one is running: sends `request`; on success toasts
    // `message(answer)` and forgets the refusal, on failure (already
    // toasted) keeps its reason. Then reads the stores again.
    const act = (request, message) => once(WRITE, async () => {
        try {
            toast(message(await request()), 'ok');
            refusal = null;
        } catch (error) {
            refusal = error.message;
        }
        await load();
    });

    const labelOfTeam = name => {
        const row = teamRows.find(team => team.name === name);
        return row ? teamKindText(row) : name;
    };

    const pinControl = row => {
        const free = teamRows.map(team => team.name).filter(name => !row.pinned_team_names.includes(name));
        const select = guard(picker({ 'aria-label': `Pin a team to ${row.name}`,
                                      dataset: { test: `store-pin-select-${row.name}` } }, free, null, labelOfTeam),
                             WRITE, manager);
        const pin = guard(h('button', {
            type: 'button', class: 'secondary', dataset: { test: `store-pin-${row.name}` },
            onclick: () => {
                const team = select.value;
                if (!team) return undefined;
                return act(() => api.put(`/teams/${enc(team)}/store`, { store: row.name }),
                    () => `Pinned ${labelOfTeam(team)} to ${row.name}.`);
            },
        }, 'Pin'), WRITE, () => manager && !!select.value);
        select.addEventListener('change', () => recheck(pin));
        return h('div', { class: 'inline-form' }, select, pin);
    };

    const pinnedList = row => (row.pinned_team_names.length
        ? h('ul', { class: 'grant-list', dataset: { test: `store-pinned-${row.name}` } },
            row.pinned_team_names.map(team => h('li', {},
                labelOfTeam(team), ' ',
                guard(h('button', {
                    type: 'button', class: 'text-btn', dataset: { test: `store-unpin-${row.name}-${team}` },
                    onclick: () => act(() => api.del(`/teams/${enc(team)}/store`),
                        () => `Unpinned ${labelOfTeam(team)}; it uses the default store again.`),
                }, 'Unpin'), WRITE, manager))))
        : h('span', { class: 'muted small', dataset: { test: `store-pinned-${row.name}` } }, 'No team pinned'));

    const table = listTable([
        { key: 'name', label: 'Store', sort: row => row.name,
          render: row => h('span', { dataset: { test: `store-name-${row.name}` } },
              h('code', {}, row.name),
              row.is_default ? [' ', h('span', { dataset: { test: `store-flag-${row.name}` } }, pill('default', 'info'))] : null) },
        { key: 'location', label: 'Location',
          render: row => h('span', { class: 'mono small', dataset: { test: `store-location-${row.name}` } },
              row.location === 'host' ? `${row.host}:${row.port}/${row.database}` : 'Account database') },
        { key: 'credential', label: 'Credential',
          render: row => h('span', { class: 'small', dataset: { test: `store-credential-${row.name}` } },
              row.credential_kind
                  ? [pill(row.credential_kind, 'muted'), ' ', h('code', {}, row.credential_ref)]
                  : '-') },
        { key: 'created_at', label: 'Added', sort: row => row.created_at, render: row => ago(row.created_at) },
        { key: 'catalogs', label: 'Catalogs', class: 'num', sort: row => row.catalogs,
          render: row => h('span', { dataset: { test: `store-catalogs-${row.name}` } }, String(row.catalogs)) },
        { key: 'teams', label: 'Pinned teams', sort: row => row.pinned_teams,
          render: row => [h('span', { class: 'small muted', dataset: { test: `store-teams-${row.name}` } },
              count(row.pinned_teams, 'team')), pinnedList(row), pinControl(row)] },
        { key: 'actions', label: '',
          render: row => guard(h('button', {
              type: 'button', class: 'secondary', dataset: { test: `store-set-default-${row.name}` },
              onclick: () => act(() => api.put('/settings/default_store', { value: row.name }),
                  answer => `New catalogs now go on ${answer.value} unless their team is pinned elsewhere.`),
          }, 'Set default'), WRITE, manager && !row.is_default) },
    ], [], { empty: 'No stores.' });
    table.id = 'stores-table';

    // The Add form: where the server finds the database and its password.
    const field = (label, control, hint = null) => h('label', {}, label, control,
        hint ? h('small', { class: 'muted' }, hint) : null);
    const input = (name, attrs = {}) => h('input', { name, autocomplete: 'off', required: true, disabled: !manager, ...attrs });
    const kind = h('select', { name: 'credential_kind', disabled: !manager },
        Object.keys(REFERENCE).map(value => h('option', { value }, value)));
    const referenceHint = h('small', { class: 'muted', id: 'store-reference-hint' }, REFERENCE.env);
    kind.addEventListener('change', () => { referenceHint.textContent = REFERENCE[kind.value]; });
    const addError = h('div', { id: 'store-add-error-slot' });
    // Says whether a store in a database of its own may be added, and what
    // the setting does not touch. Redrawn from each read.
    const gateNote = h('p', { class: 'small', id: 'store-gate-note', role: 'status' });
    const submit = guard(h('button', { type: 'submit' }, 'Add store'), WRITE, manager);
    // The fields sit in a fieldset guarded by the write's key, so while a
    // write runs (a slow connection check) nothing can be typed that the
    // form reset on success would then throw away.
    const fields = guard(h('fieldset', { id: 'store-add-fields' },
        h('div', { class: 'grid' },
            field('Name', input('name', { placeholder: 'acme', pattern: '[a-z0-9\\-]+', maxlength: '63' }),
                'Lowercase letters, digits and hyphens.'),
            field('Host', input('host', { placeholder: 'db.example.internal' })),
            field('Port', input('port', { type: 'number', value: '5432', min: '1', max: '65535' })),
            field('Database', input('database', { placeholder: 'okf_acme' }))),
        h('div', { class: 'grid' },
            field('Credential kind', kind),
            field('Credential reference', input('credential_ref', { placeholder: 'ACME_STORE_PASSWORD' }), null)),
        referenceHint,
        h('p', { class: 'muted small', id: 'store-add-note' },
            'Never type the password here. The reference names where the server finds it; the server connects to check it before it adds the store.'),
        submit), WRITE, () => separateStores);
    const form = h('form', { id: 'store-add-form' }, gateNote, fields, addError);
    form.addEventListener('submit', async event => {
        event.preventDefault();
        const data = new FormData(form);
        const body = {
            name: String(data.get('name')).trim(),
            host: String(data.get('host')).trim(),
            port: Number(data.get('port')),
            database: String(data.get('database')).trim(),
            credential_kind: String(data.get('credential_kind')),
            credential_ref: String(data.get('credential_ref')).trim(),
        };
        await once(WRITE, async () => {
            try {
                const added = await api.post('/stores', body);
                toast(`Added store ${added.name}.`, 'ok');
                addRefusal = null;
                form.reset();
                referenceHint.textContent = REFERENCE.env;
            } catch (error) {
                addRefusal = error.message;
            }
            fill(addError, refusalNote(addRefusal, 'store-add-error'));
            await load();
        });
    });

    fill(main,
        h('header', { class: 'page-head' }, h('div', {},
            h('h1', {}, 'Stores'),
            h('p', { class: 'muted' }, 'Where catalogs keep their data. A new catalog goes on its team\'s pinned store, else on the default one; a catalog never moves.')),
            h('div', { class: 'actions' },
                h('button', { type: 'button', id: 'stores-refresh', class: 'secondary', onclick: () => load() }, 'Refresh'))),
        manager ? null : h('p', { class: 'muted small', id: 'stores-readonly' }, NEEDS_EVERY_CATALOG),
        h('section', { class: 'account-section' }, stale, actionError, table),
        h('section', { class: 'account-section', id: 'stores-add' }, h('h2', {}, 'Add a store'), form));

    // Draws the gate's state and enables or disables the Add form with it.
    function showGate() {
        gateNote.className = separateStores ? 'muted small' : 'error small';
        gateNote.textContent = separateStores
            ? 'Separate stores are enabled: a store in a database of its own may be added.'
            : 'Separate stores are off, so a store in a database of its own cannot be added. '
              + 'Stores already added keep working, and so do their catalogs, Set default and Pin. '
              + 'An admin turns on the separate_stores setting in Settings '
              + '(or with okf-mcp settings set separate_stores on) to add one.';
        recheck(fields);
    }

    // Reads the stores and the teams (to pin) and redraws. Each is settled
    // on its own: a failed teams read keeps the last teams, a failed stores
    // read keeps the last stores, and either marks the page as possibly out
    // of date. A read that a newer one has overtaken draws nothing.
    async function load() {
        const current = reads();
        const [stores, teams] = await Promise.allSettled([api.get('/stores'), rowsOf('teams')]);
        if (!current()) return;
        if (stores.status === 'fulfilled') {
            storeRows = stores.value.stores;
            separateStores = stores.value.separate_stores === true;
            showGate();
        }
        if (teams.status === 'fulfilled') teamRows = teams.value;
        stale.hidden = stores.status === 'fulfilled' && teams.status === 'fulfilled';
        fill(actionError, refusal ? refusalNote(refusal, 'stores-error') : null);
        table.redraw(storeRows);
    }

    await load();
}
