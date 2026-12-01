// Teams: groups of users that own catalogs. Every user has a personal team
// of its own name; shared teams are made here. Any admin lists them; an
// admin key that reaches every catalog creates, changes and deletes them
// (plan Decision 3), and for any other the controls render disabled.
// The server enforces every rule; this page only explains what cannot work.
// A team can also be suspended here: its catalogs then refuse every
// credential but an admin's, except export, until it is lifted.
import { h, pill, fill } from '../core/dom.js';
import { api, enc } from '../core/api.js';
import { store } from '../core/store.js';
import { toast } from '../core/toast.js';
import { drawerTicket } from '../core/drawer.js';
import { latest } from '../core/latest.js';
import { ago, count, when } from '../core/format.js';
import { listTable } from '../components/list-table.js';
import { confirmDialog } from '../components/confirm.js';
import { picker, rowsOf, userChoices } from '../components/picker.js';
import { named } from '../core/labels.js';
import { canAdministerPeople, refreshIdentity } from '../core/shell.js';
import { guard, once } from '../core/pending.js';

const ROLES = ['member', 'owner'];
// The page now mounted, if any: a write that settles after the user left this
// page and came back reloads the page shown now, not the one the write started
// on (which is gone, so its list would keep showing the old rows).
let mounted = null;

function reloadMounted() {
    return mounted?.main.isConnected ? mounted.load() : undefined;
}

const NEEDS_EVERY_CATALOG = 'Changing teams needs an admin key that reaches every catalog.';

function roleSelect(attrs, selected) {
    return h('select', attrs, ROLES.map(role => h('option', { value: role, selected: role === selected }, role)));
}

export async function render(main) {
    if (!store.can('admin')) {
        main.append(h('h1', {}, 'Teams'),
            h('p', { class: 'muted', id: 'teams-denied' }, 'Managing teams needs an admin key.'));
        return;
    }
    const manager = canAdministerPeople();
    const columns = [
        { key: 'name', label: 'Name', sort: team => team.label.toLowerCase(),
          render: team => h('span', { dataset: { test: `team-${team.name}` } },
              named(team.label, team.name),
              team.personal_of ? [' ', pill('personal', 'muted')] : null,
              team.suspended_at
                  ? [' ', h('span', { dataset: { test: `team-suspended-${team.name}` } }, pill('suspended', 'error'))]
                  : null) },
        { key: 'members', label: 'Members', sort: team => team.members.length,
          render: team => count(team.members.length, 'member') },
        { key: 'catalogs', label: 'Catalogs',
          render: team => team.catalogs.length ? team.catalogs.join(', ') : h('span', { class: 'muted' }, '-') },
        { key: 'created_at', label: 'Created', sort: team => team.created_at, render: team => ago(team.created_at) },
    ];
    const table = listTable(columns, [], { onRow: team => openDetail(team.name), empty: 'No teams yet.' });
    table.id = 'teams-table';
    // fill(), not native append: the note is null for a manager (issue #302).
    fill(main,
        h('header', { class: 'page-head' },
            h('div', {},
                h('h1', {}, 'Teams'),
                h('p', { class: 'muted' }, 'Groups of users that own catalogs. Each user also has a personal team.')),
            h('div', { class: 'actions' },
                h('button', { type: 'button', id: 'team-new', disabled: !manager, onclick: openCreate }, 'New team'))),
        table,
        manager ? null : h('p', { class: 'muted small' }, NEEDS_EVERY_CATALOG));
    // The team drawer shown or loading ({name, ticket, last}), and the
    // count of its reads (see openDetail).
    let shown = null;
    let reads = 0;
    const listReads = latest(main);
    mounted = { main, load };
    await load();

    // Reads the list again; a slower older read never draws over a newer one.
    async function load() {
        const current = listReads();
        try {
            const { teams } = await api.get('/teams');
            if (current()) table.redraw(teams);
        } catch { /* toasted */ }
    }

    async function openCreate() {
        const ticket = drawerTicket(main);
        let users;
        try { users = userChoices(await rowsOf('users')); } catch { return; }
        if (!ticket.current()) return;
        const form = h('form', { id: 'team-form' },
            h('label', {}, 'Name',
                h('input', { name: 'name', required: true, pattern: '[a-z0-9-]+', autocomplete: 'off',
                             placeholder: 'lowercase letters, digits and -' })),
            h('label', {}, 'Display name', h('input', { name: 'display_name', autocomplete: 'off' })),
            h('label', {}, 'Owner', picker({ name: 'owner', required: true }, users.names, null, users.labelOf)),
            h('button', { type: 'submit' }, 'Create team'));
        form.addEventListener('submit', async event => {
            event.preventDefault();
            const data = new FormData(form);
            const name = String(data.get('name') ?? '').trim();
            try {
                await api.post('/teams', {
                    name,
                    display_name: String(data.get('display_name') ?? '').trim(),
                    owner: String(data.get('owner') ?? ''),
                });
            } catch { return; /* toasted: an invalid or taken name, or an unknown owner */ }
            toast(`Created team ${name}.`, 'ok');
            ticket.close();
            await reloadMounted();
        });
        ticket.open('New team', 'A shared team; its owner is its first member.', form);
    }

    // After a write on team `name` settles: the list is read again, and
    // the drawer that shows `name` now (if any) is drawn again through its
    // own ticket, even when it is not the drawer the write started in (it
    // was closed and opened again meanwhile); a drawer of another team is
    // left alone. `team` is the server's answer (null after a refusal, so
    // the drawer reads the team again), and `refusal` the refused write's
    // reason, which the drawer shows until the next write. When the drawer
    // shows `name` as the write settles, its read number is taken now,
    // before the list is read again: a later write, or a drawer opened
    // meanwhile, takes a newer one, so this redraw is dropped if its list
    // read answers late. A drawer of another team (shown or still loading)
    // keeps its number; and with none of `name` shown now, there is nothing
    // to redraw, since a drawer of `name` opened later reads it afresh.
    async function changed(name, team, { message = null, refusal = null, area = 'suspension' } = {}) {
        const settled = shown;
        const read = settled?.name === name && settled.ticket.current() ? ++reads : null;
        if (message) toast(message, 'ok');
        await reloadMounted();
        if (read === null) return;
        const view = shown;
        if (view?.name === name && view.ticket.current()) {
            await openDetail(name, view.ticket, { known: team, refusal, area, last: view.last, read });
        }
    }

    // A membership write (role, Remove, Add member) of `team`, started once
    // per `key` (core/pending.js). `request` resolves to the team as the
    // server answered it. Resolves to true once it was written, false when
    // it was refused (its reason stays in the drawer, which is drawn again
    // from a fresh read) and undefined when the same write was running.
    async function memberWrite(team, key, area, request, message) {
        let answer = null;
        let refused = null;
        try {
            answer = await once(key, request);
        } catch (error) {
            refused = error.message;   // already toasted by api.js
        }
        if (answer === undefined) return undefined;
        await changed(team.name, answer, { message: refused ? null : message, refusal: refused, area });
        return refused === null;
    }

    // The drawer: members with their roles, adding one, the suspension, and
    // Delete, disabled with the reason when the server would refuse it.
    // `ticket` is the drawer's claim: a re-render after a write passes the
    // one the drawer was opened with, so once the drawer is replaced or
    // dismissed the late answer is dropped. `known` is the team as a write
    // answered it (no read needed), `refusal` the reason the last write was
    // refused, and `last` what the drawer showed before. The team and the
    // users (for Add member) are settled one by one: a part that cannot be
    // read again is drawn from `last`, marked as possibly out of date, so
    // the refusal still shows and every control works again, while a part
    // that was read, or a write's answer, is never thrown away for it.
    // Every read has a number from `reads` (the next one, or `read`, which
    // `changed` took when its write settled) and only the newest draws, so
    // a read or a write that started before another never draws over it.
    async function openDetail(name, ticket = drawerTicket(main),
                              { known = null, refusal = null, area = 'suspension', last = null, read = ++reads } = {}) {
        // A redraw already overtaken (another read took a newer number).
        if (read !== reads) return;
        shown = { name, ticket, last };
        // allSettled, unlike all, waits for both and reports each one's
        // value or failure, so one failed read cannot discard the other.
        const [teamRead, usersRead] = await Promise.allSettled([
            known ?? api.get(`/teams/${enc(name)}`), rowsOf('users').then(userChoices)]);
        const teamStale = teamRead.status === 'rejected';
        const usersStale = usersRead.status === 'rejected';
        // A part that failed with nothing shown before: no drawer to keep
        // (toasted).
        if ((teamStale || usersStale) && !last) return;
        const team = teamStale ? last.team : teamRead.value;
        const users = usersStale ? last.users : usersRead.value;
        if (read !== reads || !ticket.current()) return;
        shown.last = { team, users };
        const base = `/teams/${enc(team.name)}/members`;
        const members = h('ul', { class: 'grant-list', id: 'team-members' }, team.members.map(member => {
            const role = roleSelect({ 'aria-label': `Role of ${member.user}`, disabled: !manager,
                                      dataset: { test: `member-role-${member.user}` } }, member.role);
            const key = `team:${team.name}:member:${member.user}`;
            guard(role, key, manager);
            role.addEventListener('change', async () => {
                const kept = member.role;
                const newRole = role.value;
                const done = await memberWrite(team, key, 'members',
                    async () => (await api.put(`${base}/${enc(member.user)}`, { role: newRole })).team,
                    `${member.label} is now ${newRole} of ${team.label}.`);
                if (done === false) role.value = kept;   // refused (the last owner): show the role it kept
            });
            const personal = member.user === team.personal_of;
            const remove = guard(h('button', {
                type: 'button', class: 'text-btn',
                title: personal ? 'A personal team always keeps its user.' : null,
                dataset: { test: `member-remove-${member.user}` },
                onclick: () => memberWrite(team, key, 'members',
                    () => api.del(`${base}/${enc(member.user)}`), `Removed ${member.label} from ${team.label}.`),
            }, 'Remove'), key, manager && !personal);
            return h('li', {}, named(member.label, member.user), role, remove);
        }));
        const candidates = users.names.filter(user => !team.members.some(member => member.user === user));
        const addKey = `team:${team.name}:add`;
        const add = h('form', { id: 'member-form', class: 'inline-form' },
            guard(picker({ name: 'user', required: true, 'aria-label': 'User to add' }, candidates, null, users.labelOf), addKey, manager),
            guard(roleSelect({ name: 'role', 'aria-label': 'Role' }, 'member'), addKey, manager),
            guard(h('button', { type: 'submit' }, 'Add member'), addKey, manager && candidates.length > 0));
        add.addEventListener('submit', async event => {
            event.preventDefault();
            const data = new FormData(add);
            const user = String(data.get('user') ?? '');
            await memberWrite(team, addKey, 'members',
                async () => (await api.put(`${base}/${enc(user)}`, { role: String(data.get('role') ?? 'member') })).team,
                `Added ${users.labelOf(user)} to ${team.label}.`);
        });
        const suspension = suspensionSection(team, area === 'suspension' ? refusal : null);
        const shownRefusal = where => (area === where && refusal
            ? h('p', { id: `team-${where}-error`, class: 'error small', role: 'alert' }, refusal) : null);
        const reason = team.personal_of
            ? `This is ${team.personal_of}'s personal team: it is deleted with its user.`
            : team.catalogs.length ? `It owns catalogs: ${team.catalogs.join(', ')}. Give them another owner first.` : '';
        // A pending write keyed by the team (core/pending.js): a second click,
        // in this drawer or one drawn again meanwhile, sends no second DELETE.
        const deleting = `team:${team.name}:delete`;
        const remove = guard(h('button', {
            type: 'button', id: 'team-delete', class: 'danger',
            onclick: async () => {
                const ok = await confirmDialog({
                    title: `Delete team ${team.label}?`,
                    message: 'Its memberships are deleted with it. This cannot be undone.',
                    action: 'Delete',
                });
                if (!ok) return;
                // A refused delete keeps its reason in the drawer; undefined
                // means the same delete was already running.
                const refused = await once(deleting, async () => {
                    try { await api.del(`/teams/${enc(team.name)}`); } catch (error) {
                        return error.message;   // already toasted by api.js
                    }
                    return null;
                });
                if (refused === undefined) return;
                if (refused !== null) {
                    await changed(team.name, null, { refusal: refused, area: 'delete' });
                    return;
                }
                toast(`Deleted team ${team.label}.`, 'ok');
                ticket.close();
                await reloadMounted();
            },
        }, 'Delete team'), deleting, manager && !reason);
        ticket.open(team.label, team.personal_of ? 'Personal team' : 'Team',
            teamStale || usersStale ? h('p', { id: 'team-stale', class: 'error small', role: 'status' },
                teamStale
                    ? 'Could not read this team again, so what is shown may be out of date.'
                    : 'Could not read the users again, so the users to add may be out of date.') : null,
            nameSection(team, shownRefusal('name')),
            h('dl', { class: 'facts', id: 'team-detail' },
                h('dt', {}, 'Team ID'), h('dd', {}, h('code', {}, team.name)),
                h('dt', {}, 'Catalogs'), h('dd', {}, team.catalogs.length ? team.catalogs.join(', ') : '-'),
                h('dt', {}, 'Created'), h('dd', {}, when(team.created_at))),
            h('section', {},
                h('h3', {}, 'Members'),
                members,
                add,
                shownRefusal('members')),
            suspension,
            manager ? null : h('p', { class: 'muted small' }, NEEDS_EVERY_CATALOG),
            h('section', { class: 'danger-zone' },
                h('h3', {}, 'Delete'),
                remove,
                shownRefusal('delete'),
                reason ? h('p', { id: 'team-delete-reason', class: 'muted small' }, reason) : null));
    }

    // The drawer's display-name field. A personal team is named after its
    // user, so it has none. Saving is a pending write keyed by the team
    // (core/pending.js); the list, the drawer and every label on screen are
    // read again once it settles, a refusal's reason staying in the drawer.
    function nameSection(team, refusalShown) {
        if (team.personal_of) {
            return h('p', { id: 'team-named-after', class: 'muted small' }, 'Named after its user.');
        }
        const key = `team:${team.name}:display-name`;
        const input = guard(h('input', { id: 'team-display-name', name: 'display_name',
            value: team.display_name, autocomplete: 'off', 'aria-label': 'Display name' }), key, manager);
        const save = guard(h('button', { type: 'submit', id: 'team-display-name-save' }, 'Save'), key, manager);
        const form = h('form', { id: 'team-display-name-form', class: 'inline-form' }, input, save);
        form.addEventListener('submit', event => {
            event.preventDefault();
            once(key, async () => {
                let answer = null;
                let refused = null;
                try {
                    answer = await api.patch(`/teams/${enc(team.name)}`, { display_name: input.value.trim() });
                } catch (error) {
                    refused = error.message;   // already toasted by api.js
                }
                await refreshIdentity().catch(() => {});
                await changed(team.name, answer, { message: refused ? null : 'Display name saved.', refusal: refused, area: 'name' });
            });
        });
        return h('section', {}, h('h3', {}, 'Display name'), form, refusalShown);
    }

    // The drawer's Suspension section. A suspended team's catalogs refuse
    // every credential but an admin's, except export, until it is lifted;
    // changing it needs the same admin as the other team writes. Its
    // controls are guarded by the pending-write key (core/pending.js), so
    // while a suspend or lift runs they stay disabled, in a drawer opened
    // again meanwhile too. `refusal` is the last write's refused reason.
    // Every conditional child goes through h(), never the DOM's own append,
    // which prints null as "null" (core/dom.js, issue #302).
    function suspensionSection(team, refusal) {
        const key = `team:${team.name}:suspension`;
        // Sends the write, then draws the drawer again from the answer, or
        // from a fresh read after a refusal (whose reason it then shows).
        const write = (suspension, message) => async () => {
            let answer = null;
            let refused = null;
            try {
                answer = await once(key, () => api.put(`/teams/${enc(team.name)}/suspension`, suspension));
            } catch (error) {
                refused = error.message;   // already toasted by api.js
            }
            // undefined: the same write was already running (once ignored it).
            if (answer === undefined) return;
            await changed(team.name, answer, { message: refused ? null : message, refusal: refused });
        };
        const error = refusal ? h('p', { id: 'team-suspension-error', class: 'error small', role: 'alert' }, refusal) : null;
        const heading = h('h3', {}, 'Suspension');
        if (team.suspended_at) {
            const lift = guard(h('button', { type: 'button', id: 'team-unsuspend' }, 'Lift suspension'), key, manager);
            lift.addEventListener('click',
                write({ suspended: false }, `Lifted the suspension of team ${team.name}.`));
            // Saving a new notice keeps the team suspended and its original
            // `suspended_at`: lifting and suspending again would reopen the
            // catalogs to members for a moment and reset the date.
            const notice = guard(h('textarea', { name: 'notice', maxlength: 2000, rows: 3,
                'aria-label': 'Notice for its members' }, team.suspension_notice), key, manager);
            const saveNotice = guard(h('button', { type: 'submit', id: 'team-notice-save' }, 'Save notice'), key, manager);
            const noticeForm = h('form', { id: 'team-notice-form' }, notice, saveNotice);
            noticeForm.addEventListener('submit', event => {
                event.preventDefault();
                return write({ suspended: true, notice: notice.value }, `Saved the notice of team ${team.name}.`)();
            });
            return h('section', { id: 'team-suspension' }, heading,
                h('p', {}, `Suspended since ${when(team.suspended_at)}. Its catalogs refuse everyone but admins, except export.`),
                team.suspension_notice
                    ? h('p', { class: 'muted', id: 'team-suspension-notice' }, team.suspension_notice)
                    : null,
                noticeForm,
                lift,
                error);
        }
        const notice = guard(h('textarea', { name: 'notice', maxlength: 2000, rows: 3 }), key, manager);
        const submit = guard(h('button', { type: 'submit', id: 'team-suspend', class: 'danger' }, 'Suspend'), key, manager);
        const form = h('form', { id: 'team-suspend-form' },
            h('label', {}, 'Notice for its members (optional)', notice),
            submit);
        form.addEventListener('submit', async event => {
            event.preventDefault();
            const ok = await confirmDialog({
                title: `Suspend team ${team.name}?`,
                message: 'Its catalogs stop answering everyone but admins until you lift it. '
                    + 'Members can still export them. Nothing is deleted.',
                action: 'Suspend',
            });
            if (!ok) return;
            await write({ suspended: true, notice: notice.value }, `Suspended team ${team.name}.`)();
        });
        return h('section', { id: 'team-suspension' }, heading,
            h('p', { class: 'muted small' }, 'Active. Suspending it makes its catalogs refuse everyone but admins, except export.'),
            form,
            error);
    }
}
