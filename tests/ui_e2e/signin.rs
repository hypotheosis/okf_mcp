//! Signing in as a person: an emailed setup link, a password, the console
//! showing the user, a reload that resumes the session, sign-out, and
//! signing in again with the password. A first setup with an onboarding
//! guide on another origin ends on a welcome page that links to it: a 303
//! there after the setup form's POST would be blocked by the console CSP's
//! `form-action 'self'`.

use std::time::Duration;

use axum::response::Html;
use axum::routing::get;
use axum::Router;
use chrono::Utc;
use okf_mcp::config::Config;
use okf_mcp::mail::{link, SETUP_PATH};
use okf_mcp::mail::{queue as mail_queue, Template};
use okf_mcp::store::email_tokens::{self, Purpose};
use okf_mcp::store::keys::Access;
use okf_mcp::store::settings::Brand;
use okf_mcp::store::sign_in_events::{self, Method, Outcome};
use okf_mcp::store::{ceiling, passkeys, users};
use rustwright::GotoOptions;

use crate::support::server::{files, TestServer};
use crate::ui_e2e::harness::{drive, Ui, SIGN_IN_REPORT};
use okf_mcp::store::audit::AuditActor;
use okf_mcp::store::ceiling::NewEntitlement;
use okf_mcp::store::users::AdminChange;

const PASSWORD: &str = "violet-lantern-orbit-42";

/// Makes the page's next `DELETE /api/v1/session` answer 503 without
/// reaching the server; later requests go through.
const FAIL_NEXT_SIGN_OUT: &str = "() => { const real = window.fetch; let failed = false; \
    window.fetch = (input, init) => { \
      if (!failed && init?.method === 'DELETE' && String(input).endsWith('/api/v1/session')) { \
        failed = true; \
        return Promise.resolve(new Response(JSON.stringify({ message: 'unavailable' }), \
          { status: 503, headers: { 'content-type': 'application/json' } })); } \
      return real(input, init); }; }";

/// The status of `GET /api/v1/session` with the page's cookie.
const SESSION_STATUS: &str = "async () => (await fetch('/api/v1/session')).status";

/// What the journey reports when the account's identity does not show, or
/// the stored key is not dropped, in time: the page's address (no query or
/// fragment), the `#whoami` text and the session's status, never the key, a
/// cookie or a token. The local fields come first, and the session request
/// is best-effort and bounded (two seconds), so a failed or hung request
/// shows as `error: <name>` instead of hiding the rest.
const KEY_DROP_REPORT: &str = "async () => { \
    const report = { href: location.origin + location.pathname, \
        whoami: document.getElementById('whoami')?.textContent ?? null }; \
    const controller = new AbortController(); \
    const timer = setTimeout(() => controller.abort(), 2000); \
    try { \
        report.session = (await fetch('/api/v1/session', { signal: controller.signal })).status; \
    } catch (error) { \
        report.session = `error: ${error.name}`; \
    } finally { clearTimeout(timer); } \
    return report; }";

/// A server whose `public_url` is its own address, so the login routes exist.
async fn server() -> TestServer {
    TestServer::start_with(vec![("main", files(&[("index.md", "# Main\n")]))], |base| {
        Config {
            public_url: Some(base.to_string()),
            ..Config::default()
        }
    })
    .await
}

/// The link in a queued mail's payload, as the mailer would send it.
fn link_in(job: &str, path: &str) -> String {
    let at = job.find(path).expect("the mail carries the link");
    let start = job[..at].rfind("http").expect("an absolute link");
    let end = job[at..]
        .find(|c: char| !(c.is_ascii_alphanumeric() || "/?=_-.:".contains(c)))
        .map_or(job.len(), |length| at + length);
    job[start..end].to_string()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_setup_link_sets_a_password_and_the_console_shows_the_user() {
    let server = server().await;
    let pool = &server.db.pool;
    users::create(
        pool,
        &users::NewUser {
            name: "alice",
            display_name: &okf_mcp::labels::DisplayName::parse("Alice").unwrap(),
        },
        &AuditActor::cli(),
        Utc::now(),
    )
    .await
    .expect("create alice");
    users::set_email(
        pool,
        "alice",
        Some("alice@example.com"),
        &AuditActor::cli(),
        Utc::now(),
    )
    .await
    .expect("set the email");
    crate::support::server::applied(&server.app, async {
        ceiling::entitle(
            pool,
            &NewEntitlement {
                user: "alice",
                catalog: "main",
                access: Access::Read,
            },
            &AuditActor::cli(),
            Utc::now(),
        )
        .await
        .expect("entitle");
    })
    .await;
    let alice = users::find_by_email(pool, "alice@example.com")
        .await
        .expect("find alice")
        .expect("alice exists");
    let token = email_tokens::issue(
        pool,
        &alice.id,
        Purpose::Setup,
        Duration::from_secs(3600),
        Utc::now(),
    )
    .await
    .expect("issue a setup link");
    let template = Template::Setup {
        link: link(&server.base, SETUP_PATH, &token),
        user: "alice".to_string(),
    };
    mail_queue::enqueue(
        pool,
        "alice@example.com",
        &template,
        Utc::now(),
        &Brand::default(),
    )
    .await
    .expect("queue the mail");
    let job: String = sqlx::query_scalar("SELECT convert_from(job, 'UTF8') FROM apalis.jobs")
        .fetch_one(pool)
        .await
        .expect("the queued mail");
    let link = link_in(&job, "/account/setup?token=");

    let ran = drive(server.base.clone(), move |ui| {
        ui.page
            .goto(&link, GotoOptions::default())
            .expect("open the setup link");
        ui.wait_text("#setup-form", "Confirm the password");
        // The page welcomes the display name ("Alice"), not the slug.
        ui.wait_text("main strong", "Alice");
        ui.fill("#setup-password", PASSWORD);
        ui.fill("#setup-confirm", PASSWORD);
        ui.click("#setup-submit");
        // The submit is a form POST that redirects to the console: wait for
        // the new document's identity (a check that tolerates the navigation)
        // before any script runs in it (issue #1528).
        ui.wait_text("#whoami", "Alice - read");
        ui.wait_booted();
        assert!(!ui.page.is_visible("[data-need=admin]").expect("visible"));
        // The first sign-out request fails (a 503 from a fetch wrapper):
        // the console says so and stays signed in, on the server too.
        ui.eval(FAIL_NEXT_SIGN_OUT, serde_json::json!(null));
        ui.click("#signout");
        ui.wait_text("#toasts", "Sign-out failed");
        assert!(ui.page.is_visible("#app").expect("visible"));
        assert!(!ui.page.is_visible("#login").expect("visible"));
        assert_eq!(ui.eval(SESSION_STATUS, serde_json::json!(null)), 200);
        // The retry goes through.
        ui.click("#signout");
        ui.wait_visible("#signin-form");
        assert_eq!(ui.eval(SESSION_STATUS, serde_json::json!(null)), 401);
        // Signed out on the server: a reload finds no session and goes
        // to the shared sign-in.
        ui.open("");
        ui.wait_visible("#signin-form");
        assert!(!ui.page.is_visible("#app").expect("visible"));
        ui.sign_in_password("alice@example.com", PASSWORD);
        ui.wait_text("#whoami", "Alice - read");
    })
    .await;
    if !ran {
        return;
    }
    let events = sign_in_events::recent(pool, "alice", 10)
        .await
        .expect("events");
    assert_eq!(events.len(), 2);
    assert!(matches!(
        (&events[0].method, &events[0].outcome),
        (Method::Password, Outcome::Ok)
    ));
    assert!(matches!(
        (&events[1].method, &events[1].outcome),
        (Method::Setup, Outcome::Ok)
    ));
    // `http::serve` gives requests their peer address (plan Decision 7).
    assert_eq!(events[0].ip, "127.0.0.1".parse().ok());
}

/// Serves a page at `/start/` standing in for the getting-started guide,
/// on its own port (so another origin).
///
/// # Returns
/// The guide's URL, `http://127.0.0.1:<port>/start/`.
async fn guide_host() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let url = format!("http://{}/start/", listener.local_addr().expect("address"));
    let router = Router::new().route(
        "/start/",
        get(|| async {
            Html("<!DOCTYPE html><title>guide</title><p id=\"guide\">first fifteen minutes</p>")
        }),
    );
    // Runs until the test's runtime shuts down.
    tokio::spawn(async move { axum::serve(listener, router).await });
    url
}

/// A server whose `onboarding_url` is `guide`, with a setup link for a new
/// user `alice` (no password yet); returns both.
async fn onboarding_server(guide: String) -> (TestServer, String) {
    let server = TestServer::start_with(
        vec![("main", files(&[("index.md", "# Main\n")]))],
        move |base| {
            let mut config = Config {
                public_url: Some(base.to_string()),
                ..Config::default()
            };
            config.auth.onboarding_url = Some(guide);
            config
        },
    )
    .await;
    let pool = &server.db.pool;
    users::create(
        pool,
        &users::NewUser {
            name: "alice",
            display_name: &okf_mcp::labels::DisplayName::parse("Alice").unwrap(),
        },
        &AuditActor::cli(),
        Utc::now(),
    )
    .await
    .expect("create alice");
    users::set_email(
        pool,
        "alice",
        Some("alice@example.com"),
        &AuditActor::cli(),
        Utc::now(),
    )
    .await
    .expect("set the email");
    let alice = users::find_by_email(pool, "alice@example.com")
        .await
        .expect("find alice")
        .expect("alice exists");
    let token = email_tokens::issue(
        pool,
        &alice.id,
        Purpose::Setup,
        Duration::from_secs(3600),
        Utc::now(),
    )
    .await
    .expect("issue a setup link");
    let setup = link(&server.base, SETUP_PATH, &token);
    (server, setup)
}

/// Sets alice's password on `setup`, and waits for the welcome page.
fn set_password_and_welcome(ui: &Ui, setup: &str) {
    ui.page
        .goto(setup, GotoOptions::default())
        .expect("open the setup link");
    ui.wait_text("#setup-form", "Confirm the password");
    ui.fill("#setup-password", PASSWORD);
    ui.fill("#setup-confirm", PASSWORD);
    ui.click("#setup-submit");
    ui.wait_text("#setup-welcome", "Your account is ready");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_first_setup_welcomes_then_opens_an_onboarding_guide_on_another_origin() {
    let guide = guide_host().await;
    let (server, setup) = onboarding_server(guide.clone()).await;
    let pool = server.db.pool.clone();
    let origin = server.base.clone();

    let ran = drive(server.base.clone(), move |ui| {
        set_password_and_welcome(ui, &setup);
        // Still on this origin: no redirect took the browser away.
        let href = ui.eval("() => location.origin", serde_json::json!(null));
        assert_eq!(href.as_str(), Some(origin.as_str()), "still on the console");
        ui.click("#setup-guide");
        ui.wait_visible("#guide");
        let href = ui.eval("() => location.href", serde_json::json!(null));
        assert_eq!(href.as_str(), Some(guide.as_str()), "on the guide");
        // Signed in on the way: back at the console, the session is there.
        ui.open("");
        assert_eq!(ui.eval(SESSION_STATUS, serde_json::json!(null)), 200);
    })
    .await;
    if !ran {
        return;
    }
    let events = sign_in_events::recent(&pool, "alice", 10)
        .await
        .expect("events");
    assert_eq!(events.len(), 1);
    assert!(matches!(
        (&events[0].method, &events[0].outcome),
        (Method::Setup, Outcome::Ok)
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_welcome_page_links_on_to_the_console_signed_in() {
    let guide = guide_host().await;
    let (server, setup) = onboarding_server(guide).await;

    drive(server.base.clone(), move |ui| {
        set_password_and_welcome(ui, &setup);
        ui.click("#setup-console");
        ui.wait_booted();
        ui.wait_text("#whoami", "Alice - ");
    })
    .await;
}

/// Checks the show/hide buttons of a setup or reset form: both fields start
/// masked, each button acts on its own field only, the typed value is kept
/// and no toggle submits the form. Leaves both fields filled with
/// `password` and revealed, ready to submit.
///
/// # Arguments
/// * `ui` - the page, on the form.
/// * `prefix` - `setup` or `reset`, the form's id prefix.
/// * `fields` - the buttons' field names, for the first and second input.
/// * `password` - the password to type in both.
fn exercise_reveal(ui: &Ui, prefix: &str, fields: [&str; 2], password: &str) {
    let first = format!("#{prefix}-password");
    let second = format!("#{prefix}-confirm");
    let button = |field: &str| format!("#{prefix}-form [data-reveal-for='{field}']");
    ui.wait_visible(&button(fields[0]));
    assert_eq!(ui.input_state(&first).0, "password");
    assert_eq!(ui.input_state(&second).0, "password");
    for field in fields {
        assert_eq!(ui.attribute(&button(field), "type"), "button");
        assert_eq!(ui.attribute(&button(field), "aria-pressed"), "false");
        assert_eq!(
            ui.attribute(&button(field), "aria-label"),
            format!("Show {field}")
        );
    }
    ui.fill(&first, password);
    ui.fill(&second, password);
    ui.click(&button(fields[0]));
    assert_eq!(ui.input_state(&first), ("text".into(), password.into()));
    assert_eq!(ui.input_state(&second).0, "password");
    assert_eq!(
        ui.attribute(&button(fields[0]), "aria-label"),
        format!("Hide {}", fields[0])
    );
    assert_eq!(ui.attribute(&button(fields[0]), "aria-pressed"), "true");
    // Both shown at once, to compare them.
    ui.click(&button(fields[1]));
    assert_eq!(ui.input_state(&second), ("text".into(), password.into()));
    // Hiding one leaves the other shown.
    ui.click(&button(fields[0]));
    assert_eq!(ui.input_state(&first).0, "password");
    assert_eq!(ui.input_state(&second).0, "text");
    ui.click(&button(fields[0]));
    // Still the same page: no toggle submitted the form.
    assert!(ui.present(&format!("#{prefix}-form")));
    assert!(!ui.present("#form-error"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_setup_form_reveals_each_password_field_alone_and_still_sets_the_password() {
    let guide = guide_host().await;
    let (server, setup) = onboarding_server(guide).await;
    let ran = drive(server.base.clone(), move |ui| {
        ui.page
            .goto(&setup, GotoOptions::default())
            .expect("open the setup link");
        exercise_reveal(ui, "setup", ["password", "password confirmation"], PASSWORD);
        // Submitting with both fields revealed sets the password.
        ui.click("#setup-submit");
        ui.wait_text("#setup-welcome", "Your account is ready");
    })
    .await;
    let pool = &server.db.pool;
    if ran {
        let outcome =
            okf_mcp::store::passwords::verify(pool, "alice@example.com", PASSWORD, Utc::now())
                .await
                .expect("verify");
        assert!(matches!(
            outcome,
            okf_mcp::store::passwords::SignInOutcome::Ok(_)
        ));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_reset_form_reveals_each_password_field_alone_and_still_resets_the_password() {
    let guide = guide_host().await;
    let (server, _setup) = onboarding_server(guide).await;
    let pool = &server.db.pool;
    let alice = users::find_by_email(pool, "alice@example.com")
        .await
        .expect("find alice")
        .expect("alice exists");
    let token = email_tokens::issue(
        pool,
        &alice.id,
        Purpose::Reset,
        Duration::from_secs(3600),
        Utc::now(),
    )
    .await
    .expect("issue a reset link");
    let reset = link(&server.base, "/account/reset", &token);
    let ran = drive(server.base.clone(), move |ui| {
        ui.page
            .goto(&reset, GotoOptions::default())
            .expect("open the reset link");
        exercise_reveal(
            ui,
            "reset",
            ["new password", "new password confirmation"],
            PASSWORD,
        );
        ui.click("#reset-submit");
        ui.wait_visible("#signin-form");
    })
    .await;
    if ran {
        let outcome =
            okf_mcp::store::passwords::verify(pool, "alice@example.com", PASSWORD, Utc::now())
                .await
                .expect("verify");
        assert!(matches!(
            outcome,
            okf_mcp::store::passwords::SignInOutcome::Ok(_)
        ));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refused_password_says_so_and_a_session_survives_a_reload() {
    let server = server().await;
    server
        .user_with_password("bob", "bob@example.com", PASSWORD)
        .await;
    crate::support::server::applied(&server.app, async {
        ceiling::entitle(
            &server.db.pool,
            &NewEntitlement {
                user: "bob",
                catalog: "main",
                access: Access::Write,
            },
            &AuditActor::cli(),
            Utc::now(),
        )
        .await
        .expect("entitle");
    })
    .await;

    drive(server.base.clone(), move |ui| {
        // The console's front door is the shared account sign-in.
        ui.open("");
        ui.wait_visible("#signin-form");
        ui.fill("#signin-email", "bob@example.com");
        ui.fill("#signin-password", "not-the-password-at-all");
        ui.click("#signin-submit");
        ui.wait_text("#signin-error", "incorrect");
        ui.sign_in_password("bob@example.com", PASSWORD);
        ui.wait_text("#whoami", "bob - write");
        // The cookie session resumes after a reload, with no key stored.
        ui.open("");
        ui.wait_booted();
        ui.wait_text("#whoami", "bob - write");
        assert!(!ui.page.is_visible("#login").expect("visible"));
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_account_sign_in_replaces_a_stored_key_and_sign_out_ends_both() {
    let server = server().await;
    server
        .user_with_password("carol", "carol@example.com", PASSWORD)
        .await;
    ceiling::entitle(
        &server.db.pool,
        &NewEntitlement {
            user: "carol",
            catalog: "main",
            access: Access::Read,
        },
        &AuditActor::cli(),
        Utc::now(),
    )
    .await
    .expect("entitle");
    let key = server
        .key("console-carol", Access::Read, &["main"], Some("main"))
        .await;

    drive(server.base.clone(), move |ui| {
        // A key pasted earlier stays stored in this browser.
        ui.login(&key);
        let before = ui.wait_text("#whoami", "console-carol");
        // The pitfall the exact wait below avoids: the key's identity
        // contains the account's.
        assert!(before.contains("carol - read") && before.trim() != "carol - read");
        // Then an account sign-in: its session wins at boot, and the key
        // is dropped.
        ui.sign_in_password("carol@example.com", PASSWORD);
        // Exactly "carol - read": the stored key's identity, "console-carol
        // - read", contains it, so a substring wait is met by the key's
        // page before the account session has taken over.
        ui.wait_text_is("#whoami", "carol - read", KEY_DROP_REPORT);
        // Boot drops the key before it draws `#whoami`, so this holds at
        // once on the account session's page; the bounded poll keeps the
        // read from assuming it, and its timeout names the key.
        ui.poll_eval_reporting(
            "() => localStorage.getItem('okf.key') === null",
            KEY_DROP_REPORT,
        );
        ui.click("#signout");
        ui.wait_visible("#signin-form");
        assert_eq!(ui.eval(SESSION_STATUS, serde_json::json!(null)), 401);
        // Nothing resumes after a reload.
        ui.open("");
        ui.wait_visible("#signin-form");
        assert!(!ui.page.is_visible("#app").expect("visible"));
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_key_drop_report_keeps_the_address_and_identity_when_the_session_request_fails() {
    let server = server().await;
    let address = format!("{}/ui/", server.base);
    drive(server.base.clone(), move |ui| {
        // The explicit key entry stays on the console's address.
        ui.page
            .goto(
                &format!("{}/ui/?signin=key", ui.base),
                GotoOptions::default(),
            )
            .expect("open the key entry");
        ui.wait_visible("#login");
        // A session request that works: its status, next to the address.
        let ok = ui.eval(KEY_DROP_REPORT, serde_json::json!(null));
        assert_eq!(ok["session"], 401);
        assert_eq!(ok["href"], address);
        // One that rejects.
        ui.eval(
            "() => { window.fetch = () => Promise.reject(new TypeError('down')); }",
            serde_json::json!(null),
        );
        let failed = ui.eval(KEY_DROP_REPORT, serde_json::json!(null));
        assert_eq!(failed["session"], "error: TypeError");
        assert_eq!(failed["href"], address);
        assert!(failed["whoami"].is_string());
        // One that never answers: the report aborts it and still returns.
        ui.eval(
            "() => { window.fetch = (_url, { signal }) => new Promise((_resolve, reject) => \
                signal.addEventListener('abort', () => \
                    reject(new DOMException('aborted', 'AbortError')))); }",
            serde_json::json!(null),
        );
        let hung = ui.eval(KEY_DROP_REPORT, serde_json::json!(null));
        assert_eq!(hung["session"], "error: AbortError");
        assert_eq!(hung["href"], address);
    })
    .await;
}

/// The report `sign_in_password` panics with (issue #898) names what a
/// refused sign-in left on the page: its address, the status of the answer
/// that drew it, the error line, no console and the session's status.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sign_in_report_names_the_refusal_the_page_shows() {
    let server = server().await;
    server
        .user_with_password("fay", "fay@example.com", PASSWORD)
        .await;
    let address = format!("{}/signin", server.base);
    drive(server.base.clone(), move |ui| {
        ui.page
            .goto(&format!("{}/signin", ui.base), GotoOptions::default())
            .expect("open the sign-in page");
        ui.fill("#signin-email", "fay@example.com");
        ui.fill("#signin-password", "not-the-password-at-all");
        ui.click("#signin-submit");
        ui.wait_text("#signin-error", "incorrect");
        // The error can be drawn while the document is still "interactive"
        // (issue #1276); the report only names the state it finds, so wait
        // for the load to finish before asserting the name.
        ui.poll_eval("() => document.readyState === 'complete'");
        let report = ui.eval(SIGN_IN_REPORT, serde_json::json!(null));
        assert_eq!(report["href"], address);
        assert_eq!(report["navigation_status"], 401);
        assert_eq!(report["ready_state"], "complete");
        assert_eq!(report["app_present"], false);
        assert_eq!(report["whoami_present"], false);
        assert!(report["signin_error"]
            .as_str()
            .is_some_and(|text| text.contains("incorrect")));
        assert_eq!(report["session"], 401);
        // Neither the typed password nor the address's query leaks in.
        assert!(!report.to_string().contains("not-the-password"));
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sign_out_ends_a_cookie_session_hidden_behind_a_stored_key() {
    let server = server().await;
    server
        .user_with_password("dave", "dave@example.com", PASSWORD)
        .await;
    let key = server
        .key("console-dave", Access::Read, &["main"], Some("main"))
        .await;

    drive(server.base.clone(), move |ui| {
        ui.sign_in_password("dave@example.com", PASSWORD);
        ui.wait_text("#whoami", "dave - ");
        // A key stored on top of the live session (the console's own store
        // module, so the page uses it at once), as a console that kept a
        // key from before the account sign-in would hold it.
        ui.eval(
            "async (key) => { (await import('/ui/js/core/store.js')).store.key = key; }",
            serde_json::json!(key),
        );
        ui.click("#signout");
        ui.wait_visible("#signin-form");
        // The cookie session ended on the server, and the key is gone.
        assert_eq!(ui.eval(SESSION_STATUS, serde_json::json!(null)), 401);
        assert_eq!(
            ui.eval(
                "() => localStorage.getItem('okf.key')",
                serde_json::json!(null)
            ),
            serde_json::Value::Null
        );
        ui.open("");
        ui.wait_visible("#signin-form");
        assert!(!ui.page.is_visible("#app").expect("visible"));
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_admin_session_writes_through_the_console_with_its_csrf_token() {
    let server = server().await;
    server
        .user_with_password("erin", "erin@example.com", PASSWORD)
        .await;
    crate::support::server::applied(&server.app, async {
        users::set_admin(
            &server.db.pool,
            "erin",
            AdminChange {
                on: true,
                allow_last: false,
            },
            &AuditActor::cli(),
            Utc::now(),
        )
        .await
        .expect("make erin an admin");
    })
    .await;

    let ran = drive(server.base.clone(), move |ui| {
        ui.sign_in_password("erin@example.com", PASSWORD);
        ui.wait_text("#whoami", "erin - admin");
        // After a reload the console runs on the cookie session alone.
        ui.open("");
        ui.wait_text("#whoami", "erin - admin");
        assert_eq!(
            ui.eval(
                "() => localStorage.getItem('okf.key')",
                serde_json::json!(null)
            ),
            serde_json::Value::Null
        );
        // A write through the UI: without its X-OKF-CSRF header the server
        // refuses it (403) and the user never appears.
        ui.open("/users");
        ui.click("#user-new");
        ui.fill("#user-form input[name=name]", "frank");
        ui.click("#user-form button[type=submit]");
        ui.wait_visible("[data-test=user-frank]");
        // Read back through the API, with the cookie.
        let names = ui.eval(
            "async () => (await (await fetch('/api/v1/users')).json()).users.map(u => u.name)",
            serde_json::json!(null),
        );
        assert!(
            names
                .as_array()
                .is_some_and(|names| names.iter().any(|name| name == "frank")),
            "{names}"
        );
    })
    .await;
    if !ran {
        return;
    }
    users::find(&server.db.pool, "frank")
        .await
        .expect("frank was stored");
}

/// A server whose `public_url` is its own address under the name
/// `localhost`, since WebAuthn needs a domain; the browser goes there too.
async fn passkey_server() -> (TestServer, String) {
    let server =
        TestServer::start_with(vec![("main", files(&[("index.md", "# Main\n")]))], |base| {
            Config {
                public_url: Some(base.replace("127.0.0.1", "localhost")),
                ..Config::default()
            }
        })
        .await;
    let base = server.base.replace("127.0.0.1", "localhost");
    (server, base)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sign_in_page_offers_a_passkey_under_the_console_csp() {
    let (_server, base) = passkey_server().await;
    let page = format!("{base}/signin");
    drive(base, move |ui| {
        ui.page
            .goto(&page, GotoOptions::default())
            .expect("open the sign-in page");
        // `data-ready` is set by passkey.js, so its module (and webauthn.js)
        // loaded under the CSP; `drive` fails on any console error.
        ui.wait_visible("#signin-passkey[data-ready=true]");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_setup_link_registers_a_passkey_that_then_signs_in_from_the_sign_in_page() {
    let (server, base) = passkey_server().await;
    let pool = &server.db.pool;
    users::create(
        pool,
        &users::NewUser {
            name: "alice",
            display_name: &okf_mcp::labels::DisplayName::parse("Alice").unwrap(),
        },
        &AuditActor::cli(),
        Utc::now(),
    )
    .await
    .expect("create alice");
    users::set_email(
        pool,
        "alice",
        Some("alice@example.com"),
        &AuditActor::cli(),
        Utc::now(),
    )
    .await
    .expect("set the email");
    crate::support::server::applied(&server.app, async {
        ceiling::entitle(
            pool,
            &NewEntitlement {
                user: "alice",
                catalog: "main",
                access: Access::Read,
            },
            &AuditActor::cli(),
            Utc::now(),
        )
        .await
        .expect("entitle");
    })
    .await;
    let alice = users::find_by_email(pool, "alice@example.com")
        .await
        .expect("find alice")
        .expect("alice exists");
    let token = email_tokens::issue(
        pool,
        &alice.id,
        Purpose::Setup,
        Duration::from_secs(3600),
        Utc::now(),
    )
    .await
    .expect("issue a setup link");
    let setup = link(&base, SETUP_PATH, &token);

    let ran = drive(base.clone(), move |ui| {
        ui.page
            .goto(&setup, GotoOptions::default())
            .expect("open the setup link");
        let _authenticator = ui.virtual_authenticator();
        ui.wait_visible("#setup-passkey[data-ready=true]");
        ui.fill("#setup-passkey-name", "Laptop");
        ui.click("#setup-passkey");
        ui.wait_text("#whoami", "Alice - read");
        ui.click("#signout");
        ui.wait_visible("#signin-form");
        assert_eq!(ui.eval(SESSION_STATUS, serde_json::json!(null)), 401);
        // No email typed: the authenticator offers alice's passkey.
        ui.page
            .goto(&format!("{base}/signin"), GotoOptions::default())
            .expect("open the sign-in page");
        ui.wait_visible("#signin-passkey[data-ready=true]");
        ui.click("#signin-passkey");
        ui.wait_text("#whoami", "Alice - read");
        assert_eq!(ui.eval(SESSION_STATUS, serde_json::json!(null)), 200);
    })
    .await;
    if !ran {
        return;
    }
    let stored = passkeys::list(pool, &alice.id).await.expect("list");
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].name, "Laptop");
    assert!(stored[0].last_used_at.is_some(), "it signed in");
    let used = email_tokens::peek(pool, &token, Purpose::Setup, Utc::now()).await;
    assert!(used.is_err(), "the setup link is used");
    let events = sign_in_events::recent(pool, "alice", 10)
        .await
        .expect("events");
    assert_eq!(events.len(), 2);
    assert!(matches!(
        (&events[0].method, &events[0].outcome),
        (Method::Passkey, Outcome::Ok)
    ));
    assert!(matches!(
        (&events[1].method, &events[1].outcome),
        (Method::Setup, Outcome::Ok)
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sign_in_page_offers_each_configured_provider() {
    // Edition 2021: `set_var` is a safe call; no other test reads this name.
    std::env::set_var(
        "OKF_UI_E2E_OIDC_SECRET",
        "test-secret-at-least-32-bytes-long!!",
    );
    // No provider is contacted: the page lists providers from the config.
    let server =
        TestServer::start_with(vec![("main", files(&[("index.md", "# Main\n")]))], |base| {
            Config {
                public_url: Some(base.to_string()),
                auth: okf_mcp::config::AuthConfig {
                    oidc: vec![okf_mcp::config::OidcProviderConfig {
                        id: "example".to_string(),
                        label: "Example ID".to_string(),
                        issuer: "https://id.example.com".to_string(),
                        client_id: "okf-console".to_string(),
                        client_secret_env: "OKF_UI_E2E_OIDC_SECRET".to_string(),
                        scopes: vec!["openid".to_string(), "email".to_string()],
                    }],
                    ..okf_mcp::config::AuthConfig::default()
                },
                ..Config::default()
            }
        })
        .await;
    let page = format!("{}/signin?return_to=%2Fui%2F%23%2Fkeys", server.base);
    drive(server.base.clone(), move |ui| {
        ui.page
            .goto(&page, GotoOptions::default())
            .expect("open the sign-in page");
        ui.wait_text("#signin-oidc-example", "Sign in with Example ID");
        let href = ui.eval(
            "() => document.querySelector('#signin-oidc-example').getAttribute('href')",
            serde_json::json!(null),
        );
        assert_eq!(
            href,
            "/auth/oidc/example/start?return_to=%2Fui%2F%23%2Fkeys"
        );
    })
    .await;
}
