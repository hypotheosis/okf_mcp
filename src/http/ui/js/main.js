// Boot: theme, sign-in, the shell, the router.
import { $ } from './core/dom.js';
import { store } from './core/store.js';
import { enc, ApiError, authHeaders, setUnauthorizedHandler } from './core/api.js';
import { start, route, go, parse } from './core/router.js';
import { closeDrawer } from './core/drawer.js';
import { forgetLabels } from './core/labels.js';
import { toast } from './core/toast.js';
import { accountSignInOffered, applyBrand, refreshIdentity, refreshUnassigned, setSignedOutHandler } from './core/shell.js';
import { refreshFindingsBadge } from './pages/findings.js';

// Surface script errors and CSP violations as console errors: the browser
// tests fail on any. An ApiError was already shown as a toast.
addEventListener('error', event => console.error('script error:', event.message));
addEventListener('unhandledrejection', event => {
    if (event.reason instanceof ApiError) { event.preventDefault(); return; }
    console.error('unhandled rejection:', event.reason?.message ?? String(event.reason));
});
document.addEventListener('securitypolicyviolation', event =>
    console.error('CSP violation:', event.violatedDirective, event.blockedURI));

function applyTheme(theme) {
    const chosen = theme ?? (matchMedia('(prefers-color-scheme: dark)').matches ? 'dark' : 'light');
    document.documentElement.dataset.theme = chosen;
}

// Where the shared sign-in (/signin) comes back to: this console page, hash
// deep link included. /signin keeps only a same-origin path such as this one
// (`safe_return_to`).
function signInUrl() {
    return `/signin?return_to=${encodeURIComponent(`/ui/${location.hash}`)}`;
}

// The explicit API-key entry, `/ui/?signin=key` (the "Use an API key
// instead" link on /signin): it shows the key card and never leaves for
// /signin, so the two pages cannot send a visitor back and forth.
function keyEntry() {
    return new URLSearchParams(location.search).get('signin') === 'key';
}

// Sends a signed-out visitor to the shared sign-in when the server offers
// an account sign-in and the visitor did not ask for the key card. Returns
// whether it left; the caller shows the card otherwise.
function leaveForSignIn() {
    if (keyEntry() || !accountSignInOffered()) return false;
    location.replace(signInUrl());
    return true;
}

function showLogin(message) {
    $('#app').hidden = true;
    $('#login').hidden = false;
    $('#login-signin').href = signInUrl();
    const error = $('#login-error');
    error.textContent = message ?? '';
    error.hidden = !message;
}

// The sidebar search box shows the query of the search page on screen, so a
// reloaded or linked search reads as one; elsewhere it keeps what was typed.
function syncSidebarSearch() {
    const { page, rest } = parse(location.hash);
    if (page === 'search') $('#sidebar-search-input').value = rest.join('/');
}

async function enter() {
    await refreshIdentity();
    $('#login').hidden = true;
    $('#app').hidden = false;
    await start();
    syncSidebarSearch();
    refreshFindingsBadge();
    refreshUnassigned();
}

// enter(), but a failure never leaves a blank page: a refused key is already
// back on the login card (the 401 handler), and any other failure (the
// server down, a 500) shows the card with the reason. The stored key is
// kept, so a reload retries with it.
async function enterOrRecover() {
    try {
        await enter();
    } catch (error) {
        if (error instanceof ApiError && error.status === 401) return;
        showLogin(`The console could not load: ${error.message}. Reload to retry, or sign in again.`);
    }
}

// A refused key shows the card (the visitor chose the key); an ended session
// goes back through the shared sign-in, unless the server still accepts the
// session cookie: /signin would then send the visitor straight back here, and
// the console and /signin would redirect each other forever, so the card
// shows instead. Whether a key was refused comes from the refused request
// itself, not from `store.key`: requests sent together (the identity's
// /whoami and /labels) are refused together, and the first refusal clears
// the key before the second arrives.
setUnauthorizedHandler(async ({ key: sentKey } = {}) => {
    const hadKey = !!sentKey;
    store.key = null;
    store.whoami = null;
    forgetLabels();
    store.csrf = null;
    store.session = null;
    const message = hadKey ? 'The key was refused. Sign in again.' : 'Your session ended. Sign in again.';
    if (!hadKey && accountSignInOffered()) {
        // Redirect only when the server says there is no session (401). A
        // session it still accepts would loop, and a check that cannot be
        // answered (unreachable, a 5xx) is not "signed out": the card says so.
        let noSession = false;
        try {
            const found = await fetch('/api/v1/session', { headers: authHeaders('GET', { key: null }) });
            noSession = found.status === 401;
        } catch { /* the server cannot be reached: the card says to retry */ }
        if (noSession && leaveForSignIn()) return;
    }
    showLogin(message);
});

$('#login-form').addEventListener('submit', async event => {
    event.preventDefault();
    const key = String(new FormData(event.target).get('key') ?? '').trim();
    // A plain fetch, not `api`: a refused key must not run the
    // unauthorized handler, whose later redirect or message would land over
    // this card's own.
    let answer;
    try {
        answer = await fetch('/api/v1/whoami', { headers: authHeaders('GET', { key }) });
    } catch (error) {
        showLogin(`Sign-in failed: ${error.message}`);
        return;
    }
    if (!answer.ok) {
        showLogin(answer.status === 401 ? 'That key was not accepted.' : `Sign-in failed: HTTP ${answer.status}`);
        return;
    }
    store.key = key;
    // The entry flag is spent: from here the console's address is the plain
    // one, so a later sign-out reaches the shared sign-in, and following a
    // `#/page` link stays on this document.
    if (keyEntry()) history.replaceState(null, '', `/ui/${location.hash}`);
    // The key wins over any cookie, in this browser as on the server.
    store.session = null;
    store.csrf = null;
    event.target.reset();
    await enterOrRecover();
});
// Ends this browser's console session, if it has one, whatever else is
// signed in: a stored key and a cookie session can coexist (a key pasted
// earlier, then a sign-in at /signin in another tab), and the cookie is
// HttpOnly, so only the server can say. Both requests go without the key
// (`authHeaders` with `key: null`), so they speak for the cookie alone.
// Resolves once no session is left: 2xx, or a 401 (none, or already over).
// Throws on anything else, since the session may then live on.
async function endCookieSession() {
    const found = await fetch('/api/v1/session', { headers: authHeaders('GET', { key: null }) });
    if (found.status === 401) return;
    if (!found.ok) throw new Error(`HTTP ${found.status}`);
    const { csrf } = await found.json();
    const ended = await fetch('/api/v1/session', {
        method: 'DELETE',
        headers: authHeaders('DELETE', { key: null, csrf }),
    });
    if (!ended.ok && ended.status !== 401) throw new Error(`HTTP ${ended.status}`);
}

// Forgets the credential once the server has no session left for it, and
// leaves for the shared sign-in at the console's root when the server offers
// one. The Sign out button calls it, and so does the Account page after
// signing this browser's session out, or deleting the account (with
// `message`, which the card shows, so that goes to the card instead).
function signedOut(message) {
    store.key = null;
    store.whoami = null;
    forgetLabels();
    store.csrf = null;
    store.session = null;
    history.replaceState(null, '', '/ui/');
    $('#sidebar-search-input').value = '';
    if (!message && leaveForSignIn()) return;
    showLogin(message);
}
setSignedOutHandler(signedOut);

$('#signout').addEventListener('click', async () => {
    // The session ends on the server first. If that fails (the network, a
    // 5xx) nothing is cleared: the console stays as it is and says to try
    // again, because a reload would otherwise sign straight back in.
    try {
        await endCookieSession();
    } catch (error) {
        toast(`Sign-out failed: ${error.message}. Try again.`, 'error');
        return;
    }
    signedOut();
});
$('#theme-toggle').addEventListener('click', () => {
    const next = document.documentElement.dataset.theme === 'dark' ? 'light' : 'dark';
    store.theme = next;
    applyTheme(next);
});
$('#catalog-select').addEventListener('change', event => {
    store.catalog = event.target.value;
    route();
    refreshFindingsBadge();
});
// Enter in the sidebar search shows the results in the main panel at the
// shareable #/search/<query>; a repeated query reads again (go()). A blank
// box does nothing, so no request goes out.
$('#sidebar-search').addEventListener('submit', event => {
    event.preventDefault();
    const text = $('#sidebar-search-input').value.trim();
    if (text) go(`#/search/${enc(text)}`);
});
addEventListener('hashchange', syncSidebarSearch);
$('#drawer-scrim').addEventListener('click', closeDrawer);
addEventListener('keydown', event => { if (event.key === 'Escape') closeDrawer(); });

// The brand answer says whether /signin offers an account sign-in. Not
// awaited here: the brand never holds up a live session or a stored key.
const brandAnswer = applyBrand();

// Boot. One credential is in use at a time, and a live console session
// wins over a stored key: a session exists only after an account sign-in,
// which is newer than any key pasted before it (the card is not shown while
// a session resumes). The key is then dropped, so it can never come back
// once the session ends. Without a session, a stored key is used; without
// either, the shared sign-in when the server offers an account sign-in (the
// card otherwise, and always at the explicit `/ui/?signin=key`). A server
// that cannot be reached, or that answers with an error rather than a 401,
// is not "signed out": the card says to reload, so a down server never
// sends the visitor round /signin. A plain fetch, so a 401 here is not "the
// key was refused".
async function boot() {
    let response = null;
    try {
        response = await fetch('/api/v1/session', { headers: authHeaders('GET', { key: null }) });
    } catch { /* the server is down */ }
    if (response?.ok) {
        store.session = await response.json();
        store.csrf = store.session.csrf;
        store.key = null;
        await enterOrRecover();
    } else if (store.key) {
        await enterOrRecover();
    } else {
        const answered = await brandAnswer;
        if (response?.status === 401 && answered) {
            if (!leaveForSignIn()) showLogin();
        } else if (response && response.status !== 401) {
            showLogin(`The server answered HTTP ${response.status}. Reload to retry.`);
        } else {
            showLogin('The server could not be reached. Reload to retry.');
        }
    }
}

applyTheme(store.theme);
boot();
