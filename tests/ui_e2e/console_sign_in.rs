//! The console's front door (issue #1501): with account sign-in offered, a
//! visitor to `/` or `/ui/` with no session and no stored key goes to the
//! shared `/signin` and comes back to the page they asked for; a live session
//! resumes; an ended session and a sign-out go back through `/signin`; the
//! API-key card stays reachable at `/ui/?signin=key` without a loop; and a
//! server with no `public_url`, or one that cannot answer, keeps the card.

use okf_mcp::config::Config;
use okf_mcp::store::keys::Access;
use rustwright::GotoOptions;
use serde_json::json;

use crate::support::server::{files, TestServer};
use crate::ui_e2e::harness::{drive, Ui};
use crate::ui_e2e::self_service::{console_base, login_server, member, EMAIL, PASSWORD};

/// The page's path, query and hash, as the address bar shows them.
const ADDRESS: &str = "() => location.pathname + location.search + location.hash";

/// Ends this browser's console session on the server without telling the
/// console, as an expiry or a revocation elsewhere would.
const END_SESSION_BEHIND_THE_CONSOLE: &str = "async () => { \
    const { csrf } = await (await fetch('/api/v1/session')).json(); \
    const ended = await fetch('/api/v1/session', { method: 'DELETE', \
        headers: { 'X-OKF-CSRF': csrf } }); \
    return ended.status; }";

/// Answers `GET /api/v1/whoami` with 401 whatever the credential, from the
/// first byte of every document, while the session itself stays valid.
const REFUSE_WHOAMI: &str = "(() => { const real = window.fetch; \
    window.fetch = (input, init) => String(input).includes('/api/v1/whoami') \
      ? Promise.resolve(new Response(JSON.stringify({ message: 'refused' }), \
          { status: 401, headers: { 'content-type': 'application/json' } })) \
      : real(input, init); })()";

/// Refuses `/api/v1/whoami` and `/api/v1/labels` (the identity's two
/// requests, sent together) with 401 after 500 ms each, from the first byte
/// of every document: both refusals land after `/ui/brand.json` has said an
/// account sign-in is offered, one right after the other.
const REFUSE_IDENTITY_TOGETHER_LATE: &str = "(() => { const real = window.fetch; \
    window.fetch = (input, init) => /\\/api\\/v1\\/(whoami|labels)/.test(String(input)) \
      ? new Promise(done => setTimeout(() => done(new Response( \
          JSON.stringify({ message: 'refused' }), \
          { status: 401, headers: { 'content-type': 'application/json' } })), 500)) \
      : real(input, init); })()";

/// Answers `GET /api/v1/session` with a 503, from the first byte of every
/// document.
const SESSION_CHECK_FAILS: &str = "(() => { const real = window.fetch; \
    window.fetch = (input, init) => String(input).endsWith('/api/v1/session') \
      ? Promise.resolve(new Response(JSON.stringify({ message: 'unavailable' }), \
          { status: 503, headers: { 'content-type': 'application/json' } })) \
      : real(input, init); })()";

/// Rejects `GET /api/v1/session`, as a server that is down does.
const SESSION_CHECK_UNREACHABLE: &str = "(() => { const real = window.fetch; \
    window.fetch = (input, init) => String(input).endsWith('/api/v1/session') \
      ? Promise.reject(new TypeError('down')) \
      : real(input, init); })()";

/// Makes the page's later `GET /api/v1/session` requests fail, as a server
/// that went down after the page loaded would.
const SESSION_CHECK_FAILS_LATER: &str = "() => { const real = window.fetch; \
    window.fetch = (input, init) => String(input).endsWith('/api/v1/session') \
      ? Promise.reject(new TypeError('down')) : real(input, init); }";

/// A server with no `public_url`: `/signin` offers only the API key.
async fn key_only_server() -> TestServer {
    TestServer::start(
        vec![("main", files(&[("index.md", "# Main\n")]))],
        Config::default(),
    )
    .await
}

/// Opens `path` on the journey's origin.
fn visit(ui: &Ui, path: &str) {
    ui.page
        .goto(&format!("{}{path}", ui.base), GotoOptions::default())
        .expect("navigate");
}

/// The address bar's path, query and hash.
fn address(ui: &Ui) -> String {
    ui.eval(ADDRESS, json!(null))
        .as_str()
        .unwrap_or_default()
        .to_string()
}

/// The `return_to` the shared sign-in form will send back.
fn return_to(ui: &Ui) -> String {
    ui.attribute("#signin-form input[name=return_to]", "value")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn both_landing_urls_reach_the_shared_sign_in_without_an_api_key_prompt() {
    let server = login_server().await;
    drive(console_base(&server), |ui| {
        for landing in ["/", "/ui/"] {
            visit(ui, landing);
            ui.wait_visible("#signin-form");
            assert!(
                address(ui).starts_with("/signin?"),
                "{landing}: {}",
                address(ui)
            );
            assert_eq!(return_to(ui), "/ui/", "{landing}");
            assert!(!ui.present("input[name=key]"), "{landing}");
            assert!(!ui.page.is_visible("#login").expect("visible"), "{landing}");
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_deep_link_returns_after_sign_in_and_a_live_session_resumes_without_a_loop() {
    let server = login_server().await;
    member(&server, Access::Write).await;
    drive(console_base(&server), |ui| {
        visit(ui, "/ui/#/my-keys");
        ui.wait_visible("#signin-form");
        assert_eq!(return_to(ui), "/ui/#/my-keys");
        ui.fill("#signin-email", EMAIL);
        ui.fill("#signin-password", PASSWORD);
        ui.click("#signin-submit");
        ui.wait_text("#my-keys-note", "0 of 20");
        assert_eq!(address(ui), "/ui/#/my-keys");
        // The session resumes on a reload, on the same page, with no
        // detour through /signin.
        ui.page.reload(GotoOptions::default()).expect("reload");
        ui.wait_text("#my-keys-note", "0 of 20");
        ui.wait_text("#whoami", "alice - write");
        assert_eq!(address(ui), "/ui/#/my-keys");
        // So does a fresh visit to either landing URL.
        visit(ui, "/");
        ui.wait_text("#whoami", "alice - write");
        assert!(address(ui).starts_with("/ui/"), "{}", address(ui));
        assert!(!ui.page.is_visible("#login").expect("visible"));
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_ended_session_goes_back_through_the_shared_sign_in_to_the_page_it_was_on() {
    let server = login_server().await;
    member(&server, Access::Write).await;
    drive(console_base(&server), |ui| {
        ui.sign_in_password(EMAIL, PASSWORD);
        ui.wait_text("#whoami", "alice - write");
        assert_eq!(
            ui.eval(END_SESSION_BEHIND_THE_CONSOLE, json!(null)),
            json!(204)
        );
        // The next request the console makes is refused: back to sign-in,
        // not the API-key card, remembering the page.
        ui.click("a[data-nav=my-keys]");
        ui.wait_visible("#signin-form");
        assert!(!ui.page.is_visible("#login").expect("visible"));
        assert_eq!(return_to(ui), "/ui/#/my-keys");
        ui.fill("#signin-email", EMAIL);
        ui.fill("#signin-password", PASSWORD);
        ui.click("#signin-submit");
        ui.wait_text("#my-keys-note", "0 of 20");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refusal_while_the_session_is_still_valid_shows_the_card_and_does_not_loop() {
    let server = login_server().await;
    member(&server, Access::Write).await;
    drive(console_base(&server), |ui| {
        let _refuse = ui.at_document_start(REFUSE_WHOAMI);
        visit(ui, "/signin");
        ui.fill("#signin-email", EMAIL);
        ui.fill("#signin-password", PASSWORD);
        ui.click("#signin-submit");
        // /signin would send a valid session straight back to the console,
        // so the console says what happened instead of redirecting.
        ui.wait_visible("#login");
        ui.wait_text("#login-error", "session ended");
        assert_eq!(address(ui), "/ui/");
        std::thread::sleep(std::time::Duration::from_millis(500));
        assert_eq!(address(ui), "/ui/");
        assert!(ui.page.is_visible("#login").expect("visible"));
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_api_key_alternative_opens_the_card_and_never_loops_back_to_sign_in() {
    let server = login_server().await;
    let key = server
        .key("console-admin", Access::Admin, &["main"], Some("main"))
        .await;
    drive(console_base(&server), move |ui| {
        visit(ui, "/signin");
        ui.click("#signin-api-key");
        ui.wait_visible("#login");
        assert_eq!(address(ui), "/ui/?signin=key");
        // The card still links back to the account sign-in.
        assert_eq!(
            ui.attribute("#login-signin", "href"),
            "/signin?return_to=%2Fui%2F"
        );
        // A refused key stays on the card.
        ui.fill("#login-form input[name=key]", "okf_not-a-real-key");
        ui.click("#login-form button[type=submit]");
        ui.wait_text("#login-error", "not accepted");
        assert_eq!(address(ui), "/ui/?signin=key");
        // A good one signs in.
        ui.fill("#login-form input[name=key]", &key);
        ui.click("#login-form button[type=submit]");
        ui.wait_visible("#app");
        ui.wait_text("#whoami", "console-admin");
        // The entry flag is spent once the key is in.
        assert_eq!(address(ui), "/ui/");
        // Signing out of the key session goes to the shared sign-in, which
        // offers the key again.
        ui.click("#signout");
        ui.wait_visible("#signin-form");
        ui.click("#signin-api-key");
        ui.wait_visible("#login");
        assert_eq!(address(ui), "/ui/?signin=key");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_server_without_public_url_keeps_the_api_key_card_and_does_not_loop() {
    let server = key_only_server().await;
    let key = server
        .key("console-admin", Access::Admin, &["main"], Some("main"))
        .await;
    drive(server.base.clone(), move |ui| {
        for landing in ["/", "/ui/"] {
            visit(ui, landing);
            ui.wait_visible("#login");
            assert_eq!(address(ui), "/ui/", "{landing}");
        }
        // /signin offers only the key, and its link leads to the card.
        visit(ui, "/signin");
        ui.wait_visible("#signin-api-key");
        assert!(!ui.present("#signin-form"));
        ui.click("#signin-api-key");
        ui.wait_visible("#login");
        assert_eq!(address(ui), "/ui/?signin=key");
        ui.fill("#login-form input[name=key]", &key);
        ui.click("#login-form button[type=submit]");
        ui.wait_visible("#app");
        // Signing out stays on the card: there is no account sign-in.
        ui.click("#signout");
        ui.wait_visible("#login");
        assert_eq!(address(ui), "/ui/");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_server_that_cannot_answer_shows_a_recoverable_card_not_a_redirect() {
    let server = login_server().await;
    drive(console_base(&server), |ui| {
        {
            let _failing = ui.at_document_start(SESSION_CHECK_FAILS);
            visit(ui, "/ui/");
            ui.wait_visible("#login");
            ui.wait_text("#login-error", "HTTP 503");
            assert_eq!(address(ui), "/ui/");
        }
        {
            let _down = ui.at_document_start(SESSION_CHECK_UNREACHABLE);
            visit(ui, "/ui/");
            ui.wait_visible("#login");
            ui.wait_text("#login-error", "could not be reached");
            assert_eq!(address(ui), "/ui/");
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_ended_session_that_cannot_be_confirmed_shows_the_card_not_a_redirect() {
    let server = login_server().await;
    member(&server, Access::Write).await;
    drive(console_base(&server), |ui| {
        ui.sign_in_password(EMAIL, PASSWORD);
        ui.wait_text("#whoami", "alice - write");
        assert_eq!(
            ui.eval(END_SESSION_BEHIND_THE_CONSOLE, json!(null)),
            json!(204)
        );
        ui.eval(SESSION_CHECK_FAILS_LATER, json!(null));
        ui.click("a[data-nav=my-keys]");
        ui.wait_visible("#login");
        ui.wait_text("#login-error", "session ended");
        assert!(address(ui).starts_with("/ui/"), "{}", address(ui));
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refused_stored_key_stays_on_the_card_when_both_identity_requests_fail() {
    let server = login_server().await;
    drive(console_base(&server), |ui| {
        // A stored key the server no longer accepts, on a server that offers
        // an account sign-in.
        visit(ui, "/ui/?signin=key");
        ui.wait_visible("#login");
        ui.eval(
            "() => localStorage.setItem('okf.key', 'okf_revoked_key')",
            json!(null),
        );
        let _refuse = ui.at_document_start(REFUSE_IDENTITY_TOGETHER_LATE);
        visit(ui, "/ui/");
        // The second refusal is the same key's, not an ended session: the
        // card stays, with the key's message, and nothing leaves for /signin.
        ui.wait_visible("#login");
        ui.wait_text("#login-error", "key was refused");
        std::thread::sleep(std::time::Duration::from_millis(1500));
        assert_eq!(address(ui), "/ui/");
        assert!(ui.page.is_visible("#login").expect("visible"));
        assert!(ui.text("#login-error").contains("key was refused"));
    })
    .await;
}
