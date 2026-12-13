// Coordination: what the agents working in the selected catalog are doing
// (#/coordination, and #/coordination/<room> for one room's transcript).
// Read only: who is present (as the `who` tool lists), the rooms (as
// `list_rooms`), a room's messages (as `read_room`) and the signed-in user's
// open mentions (as `inbox`). Looking moves nothing: no presence, read
// position or acknowledgement is written.
//
// Everything an agent wrote (labels, statuses, topics, bodies) is put on the
// page with h() and textContent only, never as markup. The page polls every
// POLL_MS and stops once it is left (its `main` is detached by the next
// navigation or a catalog switch).
import { h, pill } from '../core/dom.js';
import { api, enc } from '../core/api.js';
import { store } from '../core/store.js';
import { catalogLabel, ensureLabels, userLabel } from '../core/labels.js';
import { ago } from '../core/format.js';
import { listTable } from '../components/list-table.js';
import { browseHash } from '../core/router.js';

let pollMs = 5000;

// A test hook: a journey shortens the poll so it need not wait seconds.
export function setCoordinationPoll(ms) {
    pollMs = ms;
}

const text = (value, fallback = '-') => (value === null || value === undefined || value === '' ? fallback : String(value));
const body = value => h('div', { class: 'coord-body' }, value);

function sessionColumns() {
    return [
        { key: 'id', label: 'Session', class: 'mono', sort: row => row.id },
        { key: 'user', label: 'User', render: row => userLabel(row.user), sort: row => row.user },
        { key: 'label', label: 'Label', render: row => text(row.label), sort: row => row.label },
        { key: 'status', label: 'Status', render: row => body(text(row.status)), sort: row => row.status },
        { key: 'state', label: 'State', render: row => pill(row.state, row.state === 'active' ? 'ok' : 'muted'), sort: row => row.state },
        { key: 'last_seen', label: 'Last seen', render: row => ago(row.last_seen), sort: row => row.last_seen },
    ];
}

function roomColumns() {
    return [
        { key: 'name', label: 'Room', class: 'mono', sort: row => row.name },
        { key: 'topic', label: 'Topic', render: row => body(text(row.topic)) },
        { key: 'concept', label: 'Concept', render: row => (row.concept_path
            ? h('a', { href: browseHash(store.catalog, row.concept_path), class: 'mono', onclick: event => event.stopPropagation() }, row.concept_path)
            : '-') },
        { key: 'last_message_at', label: 'Last message', render: row => ago(row.last_message_at), sort: row => row.last_message_at },
        { key: 'message_count', label: 'Messages', sort: row => row.message_count },
    ];
}

function mentionColumns() {
    return [
        { key: 'age', label: 'Age', render: row => ago(row.message.created_at), sort: row => row.message.created_at },
        { key: 'room', label: 'Room', class: 'mono', sort: row => row.room },
        { key: 'target', label: 'Aimed at', render: row => (row.target.session === null
            ? 'you'
            : `session ${row.target.session}${row.target.label ? ` (${row.target.label})` : ''}`) },
        { key: 'from', label: 'From', render: row => author(row.message) },
        { key: 'body', label: 'Message', render: row => body(row.message.body) },
    ];
}

// The author's name with its session label and id, when known.
function author(message) {
    const parts = [];
    if (message.author_label) parts.push(message.author_label);
    if (message.author_session) parts.push(`session ${message.author_session}`);
    return parts.length ? `${userLabel(message.author)} (${parts.join(', ')})` : userLabel(message.author);
}

function messageRow(message) {
    return h('li', { class: 'coord-message', dataset: { id: message.id } },
        h('div', { class: 'muted' }, `${author(message)} - ${ago(message.created_at)}`),
        body(message.body));
}

export async function render(main, rest) {
    // Read once: a catalog switch routes again, into a new `main`.
    const catalog = store.catalog;
    const room = rest[0] ?? null;
    main.append(h('header', { class: 'page-head' },
        h('div', {}, h('h1', {}, 'Coordination'),
            h('p', { class: 'muted', id: 'coord-scope' },
                catalog ? `Agents working in ${catalogLabel(catalog)}.` : 'No catalog selected.'))));
    if (!catalog) return;

    const status = h('p', { class: 'muted', id: 'coord-status', role: 'status' }, 'Loading...');
    const off = h('p', { class: 'notice', id: 'coord-off', hidden: true }, 'Coordination is off on this server, so there is nothing to show.');
    const sessions = listTable(sessionColumns(), [], { empty: 'No agent session has been seen in the last 30 minutes.' });
    sessions.id = 'coord-sessions';
    const rooms = listTable(roomColumns(), [], {
        empty: 'No rooms yet.',
        onRow: row => { location.hash = `#/coordination/${enc(row.name)}`; },
    });
    rooms.id = 'coord-rooms';
    const mentions = listTable(mentionColumns(), [], { empty: 'Nothing is waiting for you.' });
    mentions.id = 'coord-mentions';
    const moreMentions = h('p', { class: 'muted', id: 'coord-more-mentions', hidden: true }, 'More mentions are waiting than are listed here.');
    const overview = h('div', { id: 'coord-overview', hidden: true },
        h('h2', { class: 'history-head' }, 'Present'), sessions,
        h('h2', { class: 'history-head' }, 'Rooms'), rooms,
        h('h2', { class: 'history-head' }, 'Your mentions'), mentions, moreMentions);
    const replaced = h('p', { class: 'notice', id: 'coord-replaced', hidden: true },
        'The room that was open here was archived and another room now has its name. Only the new room is shown.');
    const list = h('ol', { class: 'coord-messages', id: 'coord-messages' });
    const transcript = h('div', { id: 'coord-transcript', hidden: true },
        h('p', {}, h('a', { href: '#/coordination', id: 'coord-back' }, 'All rooms')),
        h('h2', { class: 'history-head', id: 'coord-room-name' }, room ?? ''),
        replaced,
        list);
    main.append(status, off, overview, transcript);

    let lastId = 0;
    // The id of the room the messages drawn belong to.
    let roomId = null;
    let loaded = false;

    const showStatus = (message, failed = false) => {
        status.textContent = message ?? '';
        status.hidden = !message;
        status.classList.toggle('error', failed);
    };

    // One read of the overview, drawn unless the page was left meanwhile.
    async function readOverview() {
        const answer = await api.get(`/catalogs/${enc(catalog)}/coordination`);
        if (!main.isConnected) return;
        if (!answer.enabled) {
            off.hidden = false;
            overview.hidden = true;
            transcript.hidden = true;
            showStatus(null);
            return;
        }
        await ensureLabels({ users: [...answer.sessions.map(s => s.user), ...answer.mentions.map(m => m.message.author)] });
        if (!main.isConnected) return;
        sessions.redraw(answer.sessions);
        rooms.redraw(answer.rooms);
        mentions.redraw(answer.mentions);
        moreMentions.hidden = !answer.more_mentions;
        overview.hidden = false;
    }

    // Reads the room's messages after the last one drawn, until none follow.
    async function readTranscript() {
        for (;;) {
            const query = new URLSearchParams({ after: String(lastId) });
            const page = await api.get(`/catalogs/${enc(catalog)}/coordination/rooms/${enc(room)}?${query}`);
            if (!main.isConnected) return;
            // A room name is reusable once its room is archived, so the
            // cursor and the messages drawn belong to one room id. Another
            // id means the name now names a different room: drop what was
            // drawn and read the new room from its start.
            if (roomId !== null && page.room_id !== roomId) {
                list.replaceChildren();
                lastId = 0;
                roomId = page.room_id;
                replaced.hidden = false;
                continue;
            }
            roomId = page.room_id;
            await ensureLabels({ users: page.messages.map(m => m.author) });
            if (!main.isConnected) return;
            list.append(...page.messages.map(messageRow));
            if (page.messages.length) lastId = page.messages[page.messages.length - 1].id;
            transcript.hidden = false;
            if (!page.more || !page.messages.length) return;
        }
    }

    async function refresh() {
        try {
            if (room === null) await readOverview();
            else {
                // The first read asks the overview whether coordination is on.
                if (!loaded) {
                    const probe = await api.get(`/catalogs/${enc(catalog)}/coordination`);
                    if (!main.isConnected) return;
                    if (!probe.enabled) {
                        off.hidden = false;
                        showStatus(null);
                        return;
                    }
                }
                await readTranscript();
            }
            if (!main.isConnected) return;
            loaded = true;
            showStatus(null);
        } catch (error) {
            if (!main.isConnected) return;
            const reason = error?.message ? ` ${error.message}` : '';
            showStatus(loaded ? `Refresh failed; what is shown may be out of date.${reason}` : `Coordination could not be loaded.${reason}`, true);
        }
    }

    // Sequential, so reads never overlap; ends when the page is left.
    await refresh();
    const tick = async () => {
        if (!main.isConnected) return;
        await refresh();
        if (main.isConnected) setTimeout(tick, pollMs);
    };
    setTimeout(tick, pollMs);
}
