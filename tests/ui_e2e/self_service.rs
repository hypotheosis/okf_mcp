//! The console signed in with an account (M12 Task 14a): password sign-in
//! from the login card's link, the "Your account" group and no Administer
//! group for a member (whose admin routes the API refuses too), the full
//! console for an admin user, sign-out ending the server's session, and My
//! keys: a key created within the ceiling (its secret shown once), a key
//! the ceiling no longer allows refused with the reason, the key limit,
//! rename and revoke. Task 14b adds My grants: revoking an OAuth grant, its
//! cap note following the ceiling `/me` gives now.
//!
//! The fixtures here (`login_server`, `console_base`, `member`, `PASSWORD`,
//! `EMAIL`) are shared with `account.rs` (Task 14b) and with `users.rs`,
//! `catalogs.rs` and `settings.rs` (Task 15).

use std::sync::{Arc, Mutex};

use chrono::Utc;
use okf_mcp::config::{AuthConfig, Config};
use okf_mcp::oauth::clients::MAX_UNBOUND_DCR;
use okf_mcp::store::audit::AuditActor;
use okf_mcp::store::ceiling;
use okf_mcp::store::keys::{self as key_rows, Access, CatalogGrant, Grants, NewKey};
use okf_mcp::store::oauth::clients::{self as client_rows, NewDcrClient};
use okf_mcp::store::settings::{self, SettingKey};
use okf_mcp::store::users;
use serde_json::json;

use crate::support::server::{files, TestServer};
use crate::ui_e2e::catalogs::switcher;
use crate::ui_e2e::harness::drive;
use okf_mcp::store::ceiling::NewEntitlement;
use okf_mcp::store::users::AdminChange;

/// alice's password in every journey: long enough, and not a common one.
pub(crate) const PASSWORD: &str = "correct horse battery staple";

/// alice's email in every journey.
pub(crate) const EMAIL: &str = "alice@example.com";

/// The statuses the API gives the page's own cookie session for admin
/// routes: listing keys, users and teams, and creating a user (with the
/// session's CSRF token, so only the access check can refuse it).
const ADMIN_ROUTE_STATUSES: &str = "async () => { \
    const { csrf } = await (await fetch('/api/v1/session')).json(); \
    const status = async (path, init) => (await fetch(path, init)).status; \
    return [await status('/api/v1/keys'), await status('/api/v1/users'), \
        await status('/api/v1/teams'), \
        await status('/api/v1/users', { method: 'POST', \
            headers: { 'X-OKF-CSRF': csrf, 'Content-Type': 'application/json' }, \
            body: JSON.stringify({ name: 'mallory' }) })]; }";

/// The login card's "Sign in with your account" link.
const SIGN_IN_HREF: &str = "() => document.querySelector('#login-signin').getAttribute('href')";

/// The status of `GET /api/v1/session` with the page's cookie.
const SESSION_STATUS: &str = "async () => (await fetch('/api/v1/session')).status";

/// A server with login on, and two catalogs, `main` and `other`, both
/// owned by the fixture user's personal team (so alice reaches neither
/// through a team).
///
/// `public_url` names `localhost`, not `127.0.0.1`: a WebAuthn relying
/// party id must be a host name, and the session cookie belongs to the
/// host the browser used, so every journey that signs in opens the console
/// through [`console_base`].
///
/// # Returns
/// The running server.
pub(crate) async fn login_server() -> TestServer {
    login_server_with(AuthConfig::default()).await
}

/// A [`login_server`] with this `[auth]` section (OIDC providers, say).
///
/// # Arguments
/// * `auth` - the server's `[auth]` configuration.
///
/// # Returns
/// The running server.
pub(crate) async fn login_server_with(auth: AuthConfig) -> TestServer {
    TestServer::start_with(
        vec![
            ("main", files(&[("index.md", "# Main\n")])),
            ("other", files(&[("index.md", "# Other\n")])),
        ],
        |base| Config {
            public_url: Some(base.replace("127.0.0.1", "localhost")),
            auth,
            ..Config::default()
        },
    )
    .await
}

/// The console's origin for journeys on a [`login_server`]: the server's
/// base with `localhost` for `127.0.0.1`. Chromium resolves `localhost`
/// to the loopback address itself.
///
/// # Returns
/// `http://localhost:<port>`.
pub(crate) fn console_base(server: &TestServer) -> String {
    server.base.replace("127.0.0.1", "localhost")
}

/// Makes alice, with [`EMAIL`] and [`PASSWORD`], entitled to `main` at
/// `access` (her whole ceiling), and reloads the key cache.
///
/// # Arguments
/// * `server` - a [`login_server`].
/// * `access` - her level on `main`: `Read` or `Write`.
///
/// # Panics
/// If a store call fails.
pub(crate) async fn member(server: &TestServer, access: Access) {
    server.user_with_password("alice", EMAIL, PASSWORD).await;
    crate::support::server::applied(&server.app, async {
        ceiling::entitle(
            &server.db.pool,
            &NewEntitlement {
                user: "alice",
                catalog: "main",
                access,
            },
            &AuditActor::cli(),
            Utc::now(),
        )
        .await
        .expect("entitle alice to main");
    })
    .await;
}

/// Creates a self-issued key of alice's called `name`, with write on
/// `main`, as My keys would, and reloads the key cache.
async fn alices_key(server: &TestServer, name: &str) {
    let catalogs = ["main".to_string()];
    let levels = [CatalogGrant {
        catalog: "main".to_string(),
        access: Some(Access::Write),
    }];
    let new = NewKey {
        name,
        access: Access::Write,
        maintenance_report: false,
        grants: Grants::Catalogs(&catalogs),
        default_catalog: Some("main"),
        actor: name,
        user: "alice",
        self_issued: true,
        expires_at: None,
        levels: &levels,
    };
    key_rows::create(
        &server.db.pool,
        &new,
        &okf_mcp::store::audit::AuditActor::cli(),
        Utc::now(),
    )
    .await
    .expect("create alice's key");
}

/// Inserts an OAuth grant of alice's, from consent signed in as her: read
/// on `main`, for a client called "Example Client". No store function
/// makes a grant without a consent round trip, so this writes the rows
/// itself and bumps the administrative generation so the poll sees it.
///
/// # Returns
/// The grant's id.
async fn alices_grant(server: &TestServer) -> String {
    alices_grant_for(server, "Example Client", "example-client").await
}

/// [`alices_grant`] for a client called `client_name`, with the grant's key
/// named `grant_name` (the page's `my-grant-<name>` test id).
async fn alices_grant_for(server: &TestServer, client_name: &str, grant_name: &str) -> String {
    let pool = &server.db.pool;
    let redirect_uris = ["https://client.example.com/callback".to_string()];
    let metadata = json!({ "redirect_uris": redirect_uris });
    let client = client_rows::insert_dcr(
        pool,
        &NewDcrClient {
            client_name: Some(client_name),
            redirect_uris: &redirect_uris,
            metadata: &metadata,
        },
        Utc::now(),
        MAX_UNBOUND_DCR,
    )
    .await
    .expect("register the client")
    .expect("under the cap");
    // `query_scalar` reads one column of one row, like `cursor.fetchone()[0]`.
    let id: String = sqlx::query_scalar(
        "INSERT INTO api_keys \
             (name, access, all_catalogs, actor, created_at, kind, client_id, user_id, self_issued) \
         SELECT $2::text, 'read', false, $3::text, now(), 'oauth', $1, u.id, true \
         FROM users u WHERE u.name = 'alice' \
         RETURNING id",
    )
    .bind(&client.client_id)
    .bind(grant_name)
    .bind(client_name)
    .fetch_one(pool)
    .await
    .expect("insert alice's grant");
    sqlx::query(
        "INSERT INTO key_catalogs (key_id, catalog_id, access) \
         SELECT $1, c.id, 'read' FROM catalogs c WHERE c.name = 'main'",
    )
    .bind(&id)
    .execute(pool)
    .await
    .expect("grant main");
    id
}

/// The key called `name`, if the store has one.
async fn key_named(server: &TestServer, name: &str) -> Option<key_rows::KeyRecord> {
    key_rows::list(&server.db.pool)
        .await
        .expect("list keys")
        .into_iter()
        .find(|record| record.name == name)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_member_signs_in_through_the_shared_page_and_sees_only_their_pages() {
    let server = login_server().await;
    member(&server, Access::Write).await;
    drive(console_base(&server), |ui| {
        // A signed-out visitor goes to the shared sign-in, whose form
        // comes back to the very page asked for.
        ui.open("/my-keys");
        ui.wait_visible("#signin-form");
        assert!(!ui.page.is_visible("#login").expect("visible"));
        assert_eq!(
            ui.attribute("#signin-form input[name=return_to]", "value"),
            "/ui/#/my-keys"
        );
        ui.fill("#signin-email", EMAIL);
        ui.fill("#signin-password", PASSWORD);
        ui.click("#signin-submit");
        ui.wait_text("#my-keys-note", "0 of 20");
        ui.wait_text("#whoami", "alice - write");
        ui.wait_visible("a[data-nav=my-keys]");
        assert!(ui
            .page
            .is_visible("a[data-nav=my-grants]")
            .expect("visible"));
        assert!(ui.page.is_visible("a[data-nav=account]").expect("visible"));
        assert!(!ui.page.is_visible("[data-need=admin]").expect("visible"));
        // Hidden is not the only guard: the API refuses her admin routes.
        assert_eq!(
            ui.eval(ADMIN_ROUTE_STATUSES, json!(null)),
            json!([403, 403, 403, 403])
        );
        // The switcher offers the ceiling's catalogs only.
        assert_eq!(switcher(ui), vec!["main".to_string()]);
        ui.click("#signout");
        ui.wait_visible("#signin-form");
        assert_eq!(ui.eval(SESSION_STATUS, json!(null)), json!(401));
        // Sign-out goes back through the shared sign-in, to the console's
        // root.
        assert_eq!(
            ui.attribute("#signin-form input[name=return_to]", "value"),
            "/ui/"
        );
        // The server ended the session: a reload goes to the sign-in again.
        ui.open("");
        ui.wait_visible("#signin-form");
        assert!(!ui.page.is_visible("#app").expect("visible"));
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_members_level_follows_the_selected_catalog() {
    let server = login_server().await;
    member(&server, Access::Write).await;
    crate::support::server::applied(&server.app, async {
        ceiling::entitle(
            &server.db.pool,
            &NewEntitlement {
                user: "alice",
                catalog: "other",
                access: Access::Read,
            },
            &AuditActor::cli(),
            Utc::now(),
        )
        .await
        .expect("entitle alice to other");
    })
    .await;
    drive(console_base(&server), |ui| {
        ui.sign_in_password(EMAIL, PASSWORD);
        // The console's own store module (the same instance the pages use).
        let can = "() => import('/ui/js/core/store.js') \
            .then(({ store }) => [store.can('read'), store.can('write'), store.can('admin')])";
        ui.select("#catalog-select", "main");
        assert_eq!(ui.eval(can, json!(null)), json!([true, true, false]));
        ui.select("#catalog-select", "other");
        assert_eq!(ui.eval(can, json!(null)), json!([true, false, false]));
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_admin_user_signs_in_and_sees_the_full_console() {
    let server = login_server().await;
    member(&server, Access::Read).await;
    crate::support::server::applied(&server.app, async {
        users::set_admin(
            &server.db.pool,
            "alice",
            AdminChange {
                on: true,
                allow_last: false,
            },
            &AuditActor::cli(),
            Utc::now(),
        )
        .await
        .expect("make alice an admin");
    })
    .await;
    drive(console_base(&server), |ui| {
        ui.sign_in_password(EMAIL, PASSWORD);
        ui.wait_text("#whoami", "admin");
        ui.wait_visible("[data-need=admin]");
        ui.wait_visible("a[data-nav=my-keys]");
        // An admin session reaches every catalog.
        assert_eq!(switcher(ui), vec!["main".to_string(), "other".to_string()]);
        ui.open("/users");
        ui.wait_text("[data-test=user-alice]", "you");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_member_creates_a_key_within_the_ceiling_and_sees_its_secret_once() {
    let server = login_server().await;
    member(&server, Access::Write).await;
    // The secret the dialog showed, handed out of the journey's thread.
    let shown = Arc::new(Mutex::new(String::new()));
    let seen = Arc::clone(&shown);
    let ran = drive(console_base(&server), move |ui| {
        ui.sign_in_password(EMAIL, PASSWORD);
        ui.open("/my-keys");
        ui.wait_text("#my-keys-note", "0 of 20");
        ui.click("#my-key-new");
        ui.wait_visible("#my-key-form");
        // The picker reads the ceiling a page at a time (issue #736).
        ui.wait_visible("#my-key-form input[name=catalog][value=main]");
        // Only the ceiling's catalogs are offered.
        assert_eq!(
            ui.eval(
                "() => [...document.querySelectorAll('#my-key-form input[name=catalog]')] \
                 .map(input => input.value)",
                json!(null)
            ),
            json!(["main"])
        );
        ui.fill("#my-key-form input[name=name]", "laptop");
        ui.click("#my-key-form input[name=catalog][value=main]");
        ui.select("#my-key-form select[name=level-main]", "write");
        ui.select("#my-key-form select[name=expires_in]", "30d");
        ui.click("#my-key-form button[type=submit]");
        ui.wait_visible("#my-key-secret");
        let secret = ui.text("#my-key-secret");
        assert!(secret.starts_with("okf_"), "{secret:?}");
        ui.click("#my-key-secret-done");
        ui.wait_hidden("#my-key-secret-dialog");
        // Once closed, the secret is nowhere in the page or its storage.
        assert_eq!(
            ui.eval(
                "(secret) => [document.documentElement.outerHTML, \
                 ...Object.values(localStorage), ...Object.values(sessionStorage)] \
                 .some(text => text.includes(secret))",
                json!(secret)
            ),
            json!(false)
        );
        ui.wait_text("[data-test=my-key-laptop]", "laptop");
        ui.wait_text("#my-keys-note", "1 of 20");
        *seen.lock().expect("the secret's lock") = secret;
    })
    .await;
    if !ran {
        return;
    }
    let key = key_named(&server, "laptop").await.expect("the key exists");
    assert!(key.self_issued);
    assert_eq!(key.user.as_deref(), Some("alice"));
    assert!(key.expires_at.is_some());
    assert_eq!(key.catalog_access.get("main").copied(), Some(Access::Write));
    // The secret the page showed is the key's own.
    let secret = shown.lock().expect("the secret's lock").clone();
    let principal = server
        .app
        .find_key(&secret)
        .await
        .unwrap()
        .expect("the secret signs in");
    assert_eq!(principal.key_id, key.id);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_lifetime_limit_shapes_the_expiry_choices_and_the_longest_is_the_default() {
    let server = login_server().await;
    member(&server, Access::Write).await;
    crate::support::server::applied(&server.app, async {
        settings::set(
            &server.db.pool,
            SettingKey::MaxKeyLifetime,
            "30d",
            &AuditActor::cli(),
            Utc::now(),
        )
        .await
        .expect("limit key lifetimes to 30 days");
    })
    .await;
    // The expiry the API reports for the new key, handed out of the
    // journey's thread.
    let reported = Arc::new(Mutex::new(String::new()));
    let seen = Arc::clone(&reported);
    let ran = drive(console_base(&server), move |ui| {
        ui.sign_in_password(EMAIL, PASSWORD);
        ui.open("/my-keys");
        ui.click("#my-key-new");
        ui.wait_visible("#my-key-form");
        // 7 days fits under the limit; 30 days is the limit itself (offered
        // once, as "the longest allowed", and chosen); 90 days, a year and
        // Never are past it.
        assert_eq!(
            ui.eval(
                "() => { const select = document.querySelector('#my-key-form select[name=expires_in]'); \
                 return { values: [...select.options].map(option => option.value), \
                 chosen: select.value, label: select.selectedOptions[0].textContent }; }",
                json!(null)
            ),
            json!({
                "values": ["7d", "longest"],
                "chosen": "longest",
                "label": "30 days (the longest allowed)",
            })
        );
        ui.fill("#my-key-form input[name=name]", "bounded");
        ui.click("#my-key-form input[name=catalog][value=main]");
        ui.click("#my-key-form button[type=submit]");
        ui.wait_visible("#my-key-secret");
        ui.click("#my-key-secret-done");
        ui.wait_text("[data-test=my-key-bounded]", "bounded");
        let expires = ui.eval(
            "async () => (await (await fetch('/api/v1/me/keys')).json()) \
             .keys.find(key => key.name === 'bounded').expires_at",
            json!(null),
        );
        *seen.lock().expect("the expiry's lock") =
            expires.as_str().expect("an expiry").to_string();
    })
    .await;
    if !ran {
        return;
    }
    // The page sent no expiry, so the server set its limit: about now + 30d.
    let expires = chrono::DateTime::parse_from_rfc3339(&reported.lock().expect("lock"))
        .expect("an RFC 3339 expiry")
        .with_timezone(&Utc);
    let expected = Utc::now() + chrono::TimeDelta::days(30);
    assert!(
        (expected - expires).num_seconds().abs() < 300,
        "expires {expires}, expected about {expected}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_ceiling_lowered_during_the_session_shows_on_my_keys_without_a_reload() {
    let server = login_server().await;
    member(&server, Access::Write).await;
    alices_key(&server, "laptop").await;
    let pool = server.db.pool.clone();
    let app = Arc::clone(&server.app);
    // The journey runs on a blocking thread; this handle lets it run the
    // admin's changes on the test's runtime mid-session.
    let runtime = tokio::runtime::Handle::current();
    drive(console_base(&server), move |ui| {
        ui.sign_in_password(EMAIL, PASSWORD);
        ui.wait_text("#whoami", "alice - write");
        let cell = "#my-keys-table tr:has([data-test=my-key-laptop]) td:nth-child(2)";
        // An admin lowers main to read. The page is not reloaded: My keys
        // is reached through the nav link (a hash change).
        runtime.block_on(async {
            crate::support::server::applied(&app, async {
                ceiling::entitle(&pool, &NewEntitlement { user: "alice", catalog: "main", access: Access::Read }, &AuditActor::cli(), Utc::now())
                    .await
                    .expect("lower main to read");
            })
            .await;
        });
        ui.click("a[data-nav=my-keys]");
        ui.wait_text(cell, "(capped to read)");
        ui.click("[data-test=my-key-laptop]");
        ui.wait_text("#drawer dl.facts", "(capped to read)");
        ui.click("#drawer-close");
        // The New key form offers no more than read now.
        ui.click("#my-key-new");
        ui.wait_visible("#my-key-form select[name=level-main]");
        assert_eq!(
            ui.eval(
                "() => [...document.querySelectorAll('#my-key-form select[name=level-main] option')] \
                 .map(option => option.value)",
                json!(null)
            ),
            json!(["read"])
        );
        ui.click("#drawer-close");
        // Then main is taken away altogether.
        runtime.block_on(async {
            crate::support::server::applied(&app, async {
                ceiling::unentitle(&pool, "alice", "main", &AuditActor::cli(), Utc::now())
                    .await
                    .expect("take main away");
            })
            .await;
        });
        ui.click("a[data-nav=recent]");
        ui.wait_hidden("#my-keys-table");
        ui.click("a[data-nav=my-keys]");
        ui.wait_text(cell, "(outside your ceiling now)");
        ui.wait_text("#my-keys-note", "reaches no catalog");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_admin_issued_key_for_every_catalog_shows_its_level() {
    let server = login_server().await;
    member(&server, Access::Write).await;
    let new = NewKey {
        name: "ops",
        access: Access::Admin,
        maintenance_report: false,
        grants: Grants::All,
        default_catalog: None,
        actor: "ops",
        user: "alice",
        self_issued: false,
        expires_at: None,
        levels: &[],
    };
    crate::support::server::applied(&server.app, async {
        key_rows::create(
            &server.db.pool,
            &new,
            &okf_mcp::store::audit::AuditActor::cli(),
            Utc::now(),
        )
        .await
        .expect("an admin issues alice a key for every catalog");
    })
    .await;
    drive(console_base(&server), |ui| {
        ui.sign_in_password(EMAIL, PASSWORD);
        ui.open("/my-keys");
        ui.wait_text(
            "#my-keys-table tr:has([data-test=my-key-ops]) td:nth-child(2)",
            "All catalogs admin",
        );
        ui.click("[data-test=my-key-ops]");
        ui.wait_text("#drawer dl.facts", "All catalogs admin");
        ui.wait_text("#drawer dl.facts", "an admin (not capped by your ceiling)");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_key_the_ceiling_no_longer_allows_is_refused_and_names_the_limit() {
    let server = login_server().await;
    member(&server, Access::Write).await;
    let pool = server.db.pool.clone();
    let app = Arc::clone(&server.app);
    // The journey runs on a blocking thread; this handle lets it run the
    // admin's change on the test's runtime while the form is open.
    let runtime = tokio::runtime::Handle::current();
    let ran = drive(console_base(&server), move |ui| {
        ui.sign_in_password(EMAIL, PASSWORD);
        ui.open("/my-keys");
        ui.click("#my-key-new");
        ui.fill("#my-key-form input[name=name]", "too-much");
        ui.click("#my-key-form input[name=catalog][value=main]");
        ui.select("#my-key-form select[name=level-main]", "write");
        runtime.block_on(async {
            crate::support::server::applied(&app, async {
                ceiling::unentitle(&pool, "alice", "main", &AuditActor::cli(), Utc::now())
                    .await
                    .expect("take main away");
            })
            .await;
        });
        ui.click("#my-key-form button[type=submit]");
        // The 422 (`limit: "ceiling"`) says why.
        ui.wait_text("#toasts", "not among the catalogs you may use");
        // The form stays filled and no secret was shown.
        assert!(ui.page.is_visible("#my-key-form").expect("visible"));
        assert!(!ui.page.is_visible("#my-key-secret").expect("visible"));
    })
    .await;
    if !ran {
        return;
    }
    assert!(key_named(&server, "too-much").await.is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn at_the_key_limit_new_key_is_disabled_and_says_why() {
    let server = login_server().await;
    member(&server, Access::Write).await;
    settings::set(
        &server.db.pool,
        SettingKey::MaxKeysPerUser,
        "1",
        &AuditActor::cli(),
        Utc::now(),
    )
    .await
    .expect("limit alice to one key");
    alices_key(&server, "laptop").await;
    drive(console_base(&server), |ui| {
        ui.sign_in_password(EMAIL, PASSWORD);
        ui.open("/my-keys");
        ui.wait_text("[data-test=my-key-laptop]", "laptop");
        ui.wait_visible("#my-key-new[disabled]");
        ui.wait_text("#my-keys-note", "the most allowed");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_member_renames_a_key_then_revokes_it() {
    let server = login_server().await;
    member(&server, Access::Write).await;
    alices_key(&server, "laptop").await;
    let ran = drive(console_base(&server), |ui| {
        ui.sign_in_password(EMAIL, PASSWORD);
        ui.open("/my-keys");
        ui.click("[data-test=my-key-laptop]");
        ui.wait_visible("#my-key-rename-form");
        ui.fill("#my-key-rename-form input[name=name]", "desk");
        ui.click("#my-key-rename-form button[type=submit]");
        ui.wait_text("[data-test=my-key-desk]", "desk");
        ui.wait_text("#drawer-title", "desk");
        ui.click("#my-key-revoke");
        ui.click("#confirm-ok");
        // Revoked keys are hidden until asked for.
        ui.wait_text_gone("#my-keys-table", "desk");
        ui.click("#my-keys-show-old");
        ui.wait_text("[data-test=my-key-state-desk]", "revoked");
    })
    .await;
    if !ran {
        return;
    }
    let key = key_named(&server, "desk").await.expect("the renamed key");
    assert!(key.revoked_at.is_some());
    assert!(key_named(&server, "laptop").await.is_none());
}

/// Issue #1271: a rename held in flight runs once. A double submit sends one
/// request, and the drawer closed and opened again meanwhile draws its form
/// disabled; it works again once the write settles. Issue #1334: the
/// reopened drawer then shows the new name, not the row's old one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_rename_runs_once_and_settles_in_a_reopened_drawer() {
    let server = login_server().await;
    member(&server, Access::Write).await;
    alices_key(&server, "laptop").await;
    let path = format!(
        "/me/keys/{}",
        key_named(&server, "laptop").await.expect("the key").id
    );
    let ran = drive(console_base(&server), move |ui| {
        ui.sign_in_password(EMAIL, PASSWORD);
        ui.open("/my-keys");
        ui.click("[data-test=my-key-laptop]");
        ui.wait_visible("#my-key-rename-form");
        ui.fill("#my-key-rename-form input[name=name]", "desk");
        ui.hold_next("PATCH", &path);
        assert!(
            ui.click_twice("#my-key-rename-form button[type=submit]"),
            "the Rename button was not disabled while its write ran"
        );
        assert_eq!(ui.held_matches(), 1, "a second rename was sent");
        ui.click("#drawer-close");
        ui.click("[data-test=my-key-laptop]");
        ui.wait_visible("#my-key-rename-form button[disabled]");
        ui.wait_visible("#my-key-rename-form input[disabled]");
        assert!(
            ui.click_twice("#my-key-rename-form button[type=submit]"),
            "the redrawn Rename is not disabled"
        );
        assert_eq!(ui.held_matches(), 1, "the redrawn Rename sent a second one");
        ui.release_held();
        ui.wait_text("#toasts", "Renamed laptop to desk");
        ui.wait_text("#drawer-title", "desk");
        ui.wait_visible("#my-key-rename-form button:not([disabled])");
        ui.wait_visible("#my-key-rename-form input:not([disabled])");
        assert_eq!(
            ui.eval(
                "() => document.querySelector('#my-key-rename-form input').value",
                json!(null)
            ),
            json!("desk"),
            "the reopened drawer kept the old name"
        );
    })
    .await;
    if !ran {
        return;
    }
    assert!(key_named(&server, "desk").await.is_some());
    assert!(key_named(&server, "laptop").await.is_none());
}

/// Issue #1271: a revoke held in flight runs once, so no second request
/// answers a spurious 404, and the drawer opened again stays disabled.
/// Issue #1334: once the revoke settles, the reopened drawer no longer
/// offers Revoke for the revoked key.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_revoke_runs_once_and_settles_in_a_reopened_drawer() {
    let server = login_server().await;
    member(&server, Access::Write).await;
    alices_key(&server, "laptop").await;
    let path = format!(
        "/me/keys/{}",
        key_named(&server, "laptop").await.expect("the key").id
    );
    let ran = drive(console_base(&server), move |ui| {
        ui.sign_in_password(EMAIL, PASSWORD);
        ui.open("/my-keys");
        ui.click("[data-test=my-key-laptop]");
        ui.wait_visible("#my-key-revoke");
        ui.hold_next("DELETE", &path);
        ui.click("#my-key-revoke");
        ui.click("#confirm-ok");
        ui.wait_visible("#my-key-revoke[disabled]");
        assert_eq!(ui.held_matches(), 1);
        ui.click("#drawer-close");
        ui.click("[data-test=my-key-laptop]");
        ui.wait_visible("#my-key-revoke[disabled]");
        assert!(
            ui.click_twice("#my-key-revoke"),
            "the redrawn Revoke is not disabled"
        );
        assert_eq!(ui.held_matches(), 1, "a second revoke was sent");
        ui.release_held();
        ui.wait_text("#toasts", "Revoked laptop");
        ui.wait_hidden("#my-key-revoke");
        ui.wait_text_gone("#my-keys-table", "laptop");
        let toasts = ui.text("#toasts").to_lowercase();
        assert!(
            !toasts.contains("404") && !toasts.contains("not found"),
            "a second revoke toasted an error: {toasts}"
        );
    })
    .await;
    if !ran {
        return;
    }
    let key = key_named(&server, "laptop").await.expect("the key");
    assert!(key.revoked_at.is_some());
}

/// Issue #1474: a rename held in flight while the user leaves My keys and
/// comes back settles in the drawer opened on the new page, and that page's
/// table, read before the write settled, is read again and shows the new
/// name.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_rename_settling_after_leaving_and_returning_updates_the_table() {
    let server = login_server().await;
    member(&server, Access::Write).await;
    alices_key(&server, "laptop").await;
    let path = format!(
        "/me/keys/{}",
        key_named(&server, "laptop").await.expect("the key").id
    );
    let ran = drive(console_base(&server), move |ui| {
        ui.sign_in_password(EMAIL, PASSWORD);
        ui.open("/my-keys");
        ui.click("[data-test=my-key-laptop]");
        ui.wait_visible("#my-key-rename-form");
        ui.fill("#my-key-rename-form input[name=name]", "desk");
        ui.hold_next("PATCH", &path);
        ui.click("#my-key-rename-form button[type=submit]");
        ui.wait_visible("#my-key-rename-form button[disabled]");
        ui.open("/my-grants");
        ui.wait_visible("#my-grants-table");
        ui.open("/my-keys");
        ui.wait_visible("[data-test=my-key-laptop]");
        // The drawer outlives the page that opened it: close it to reach the row.
        ui.click("#drawer-close");
        ui.click("[data-test=my-key-laptop]");
        ui.wait_visible("#my-key-rename-form button[disabled]");
        ui.release_held();
        ui.wait_text("#toasts", "Renamed laptop to desk");
        ui.wait_text("#drawer-title", "desk");
        ui.wait_text("#my-keys-table", "desk");
        ui.wait_text_gone("#my-keys-table", "laptop");
    })
    .await;
    if !ran {
        return;
    }
    assert!(key_named(&server, "desk").await.is_some());
}

/// Issue #1474: a revoke held in flight while the user leaves My keys and
/// comes back settles by closing the drawer on the new page, and that
/// page's table no longer lists the revoked key.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_revoke_settling_after_leaving_and_returning_updates_the_table() {
    let server = login_server().await;
    member(&server, Access::Write).await;
    alices_key(&server, "laptop").await;
    let path = format!(
        "/me/keys/{}",
        key_named(&server, "laptop").await.expect("the key").id
    );
    let ran = drive(console_base(&server), move |ui| {
        ui.sign_in_password(EMAIL, PASSWORD);
        ui.open("/my-keys");
        ui.click("[data-test=my-key-laptop]");
        ui.wait_visible("#my-key-revoke");
        ui.hold_next("DELETE", &path);
        ui.click("#my-key-revoke");
        ui.click("#confirm-ok");
        ui.wait_visible("#my-key-revoke[disabled]");
        ui.open("/my-grants");
        ui.wait_visible("#my-grants-table");
        ui.open("/my-keys");
        ui.wait_visible("[data-test=my-key-laptop]");
        // The drawer outlives the page that opened it: close it to reach the row.
        ui.click("#drawer-close");
        ui.click("[data-test=my-key-laptop]");
        ui.wait_visible("#my-key-revoke[disabled]");
        ui.release_held();
        ui.wait_text("#toasts", "Revoked laptop");
        ui.wait_hidden("#my-key-revoke");
        ui.wait_text_gone("#my-keys-table", "laptop");
    })
    .await;
    if !ran {
        return;
    }
    let key = key_named(&server, "laptop").await.expect("the key");
    assert!(key.revoked_at.is_some());
}

/// Issue #1474: a key created while the user leaves My keys and comes back
/// still appears in the table of the page they came back to, which was read
/// before the key existed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_key_created_after_leaving_and_returning_appears_in_the_table() {
    let server = login_server().await;
    member(&server, Access::Write).await;
    let ran = drive(console_base(&server), move |ui| {
        ui.sign_in_password(EMAIL, PASSWORD);
        ui.open("/my-keys");
        ui.wait_text("#my-keys-note", "0 of 20");
        ui.click("#my-key-new");
        ui.wait_visible("#my-key-form input[name=catalog][value=main]");
        ui.fill("#my-key-form input[name=name]", "laptop");
        ui.click("#my-key-form input[name=catalog][value=main]");
        ui.hold_next("POST", "/me/keys");
        ui.click("#my-key-form button[type=submit]");
        ui.open("/my-grants");
        ui.wait_visible("#my-grants-table");
        ui.open("/my-keys");
        ui.wait_text("#my-keys-note", "0 of 20");
        ui.release_held();
        ui.wait_visible("#my-key-secret");
        ui.click("#my-key-secret-done");
        ui.wait_text("[data-test=my-key-laptop]", "laptop");
        ui.wait_text("#my-keys-note", "1 of 20");
    })
    .await;
    if !ran {
        return;
    }
    assert!(key_named(&server, "laptop").await.is_some());
}

/// PR #1366 review: a rename succeeds and its list read answers late; the
/// key is revoked meanwhile and its revoked drawer opened. The rename's late
/// answer must not draw the key, active as the PATCH returned it, over the
/// revoked drawer with Rename and Revoke offered again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_renames_late_list_read_never_redraws_a_revoked_key_as_active() {
    let server = login_server().await;
    member(&server, Access::Write).await;
    alices_key(&server, "laptop").await;
    let ran = drive(console_base(&server), |ui| {
        ui.sign_in_password(EMAIL, PASSWORD);
        ui.open("/my-keys");
        ui.click("[data-test=my-key-laptop]");
        ui.wait_visible("#my-key-rename-form");
        ui.fill("#my-key-rename-form input[name=name]", "desk");
        ui.hold_answer("GET", "/api/v1/me/keys", || {
            ui.click("#my-key-rename-form button[type=submit]");
        });
        ui.wait_text("#toasts", "Renamed laptop to desk");
        ui.click("#my-key-revoke");
        ui.click("#confirm-ok");
        ui.wait_text("#toasts", "Revoked");
        ui.click("#my-keys-show-old");
        ui.wait_text("[data-test=my-key-state-desk]", "revoked");
        ui.click("[data-test=my-key-desk]");
        ui.wait_text("#drawer-title", "desk");
        assert!(!ui.present("#my-key-rename-form"));
        ui.release_held();
        assert!(
            !ui.present("#my-key-rename-form"),
            "the rename's late list read redrew the revoked key with Rename"
        );
        assert!(
            !ui.present("#my-key-revoke"),
            "the rename's late list read redrew the revoked key with Revoke"
        );
    })
    .await;
    if !ran {
        return;
    }
    let key = key_named(&server, "desk").await.expect("the renamed key");
    assert!(key.revoked_at.is_some());
}

/// PR #1366 review: the server takes a rename, but its answer reaches the
/// page only after a revoke of the key has settled and the revoked drawer
/// was opened. The rename's key, active as it was before the revoke, must
/// not be drawn over the revoked drawer.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_rename_answered_after_a_revoke_never_redraws_the_key_as_active() {
    let server = login_server().await;
    member(&server, Access::Write).await;
    alices_key(&server, "laptop").await;
    let path = format!(
        "/me/keys/{}",
        key_named(&server, "laptop").await.expect("the key").id
    );
    let ran = drive(console_base(&server), move |ui| {
        // Counts the page's requests, so the rename's list read can be
        // waited for below.
        let _tracking = ui.track_fetches();
        ui.sign_in_password(EMAIL, PASSWORD);
        ui.open("/my-keys");
        ui.click("[data-test=my-key-laptop]");
        ui.wait_visible("#my-key-rename-form");
        ui.fill("#my-key-rename-form input[name=name]", "desk");
        ui.hold_answer("PATCH", &path, || {
            ui.click("#my-key-rename-form button[type=submit]");
        });
        ui.click("#my-key-revoke");
        ui.click("#confirm-ok");
        ui.wait_text("#toasts", "Revoked");
        ui.click("#my-keys-show-old");
        ui.wait_text("[data-test=my-key-state-desk]", "revoked");
        ui.click("[data-test=my-key-desk]");
        ui.wait_text("#drawer-title", "desk");
        assert!(!ui.present("#my-key-rename-form"));
        ui.release_held();
        ui.wait_text("#toasts", "Renamed laptop to desk");
        // The rename redraws after its list read: let that finish first.
        ui.wait_fetches_settled();
        assert!(
            !ui.present("#my-key-rename-form"),
            "the late rename answer redrew the revoked key with Rename"
        );
        assert!(
            !ui.present("#my-key-revoke"),
            "the late rename answer redrew the revoked key with Revoke"
        );
    })
    .await;
    if !ran {
        return;
    }
    let key = key_named(&server, "desk").await.expect("the renamed key");
    assert!(key.revoked_at.is_some());
}

/// PR #1366 review: a settled rename's key must not outlive its list read.
/// The key is renamed elsewhere afterwards and the page shows the newer name;
/// a refused rename then keeps that name, not the one the first rename left.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refusal_after_a_rename_elsewhere_keeps_the_newer_name() {
    let server = login_server().await;
    member(&server, Access::Write).await;
    alices_key(&server, "laptop").await;
    let id = key_named(&server, "laptop").await.expect("the key").id;
    let pool = server.db.pool.clone();
    // The journey runs on a blocking thread; this handle lets it rename the
    // key on the test's runtime mid-session.
    let runtime = tokio::runtime::Handle::current();
    let ran = drive(console_base(&server), move |ui| {
        ui.sign_in_password(EMAIL, PASSWORD);
        ui.open("/my-keys");
        ui.click("[data-test=my-key-laptop]");
        ui.wait_visible("#my-key-rename-form");
        ui.fill("#my-key-rename-form input[name=name]", "desk");
        ui.click("#my-key-rename-form button[type=submit]");
        ui.wait_text("[data-test=my-key-desk]", "desk");
        ui.wait_text("#drawer-title", "desk");
        ui.click("#drawer-close");
        runtime.block_on(async {
            key_rows::rename_by_id(&pool, &id, "workstation")
                .await
                .expect("rename the key elsewhere");
        });
        // Through the nav links, not a page load: the page's module state
        // stays.
        ui.click("a[data-nav=account]");
        ui.click("a[data-nav=my-keys]");
        ui.click("[data-test=my-key-workstation]");
        ui.wait_text("#drawer-title", "workstation");
        // The server refuses a name with a space.
        ui.fill("#my-key-rename-form input[name=name]", "no spaces");
        ui.click("#my-key-rename-form button[type=submit]");
        ui.wait_text("#my-key-rename-error", "must be letters");
        assert_eq!(
            ui.text("#drawer-title"),
            "workstation",
            "the refusal redrew the drawer from the first rename's key"
        );
    })
    .await;
    if !ran {
        return;
    }
    assert!(key_named(&server, "workstation").await.is_some());
}

/// Issue #1271: a refused rename or revoke keeps its reason in the drawer,
/// under its own control, and the controls work again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refused_rename_or_revoke_keeps_its_reason_in_the_drawer() {
    let server = login_server().await;
    member(&server, Access::Write).await;
    alices_key(&server, "laptop").await;
    let path = format!(
        "/me/keys/{}",
        key_named(&server, "laptop").await.expect("the key").id
    );
    let ran = drive(console_base(&server), move |ui| {
        ui.sign_in_password(EMAIL, PASSWORD);
        ui.open("/my-keys");
        ui.click("[data-test=my-key-laptop]");
        ui.wait_visible("#my-key-rename-form");
        ui.fail_next("PATCH", &path, 409, "rename refused by the test");
        ui.fill("#my-key-rename-form input[name=name]", "desk");
        ui.click("#my-key-rename-form button[type=submit]");
        ui.wait_text("#my-key-rename-error", "rename refused by the test");
        ui.wait_visible("#my-key-rename-form button:not([disabled])");
        // What was typed stays, to try again.
        assert_eq!(
            ui.eval(
                "() => document.querySelector('#my-key-rename-form input').value",
                json!(null)
            ),
            json!("desk")
        );
        ui.fail_next("DELETE", &path, 409, "revoke refused by the test");
        ui.click("#my-key-revoke");
        ui.click("#confirm-ok");
        ui.wait_text("#my-key-revoke-error", "revoke refused by the test");
        ui.wait_visible("#my-key-revoke:not([disabled])");
        assert!(!ui.present("#my-key-rename-error"));
    })
    .await;
    if !ran {
        return;
    }
    let key = key_named(&server, "laptop")
        .await
        .expect("the key is unchanged");
    assert!(key.revoked_at.is_none());
}

/// Issue #1334: a rename held in flight is refused by the server after the
/// drawer was closed and opened again; the reopened drawer keeps the reason
/// and what was typed, not only the toast.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refusal_settling_after_a_reopen_shows_in_the_reopened_drawer() {
    let server = login_server().await;
    member(&server, Access::Write).await;
    alices_key(&server, "laptop").await;
    let path = format!(
        "/me/keys/{}",
        key_named(&server, "laptop").await.expect("the key").id
    );
    let ran = drive(console_base(&server), move |ui| {
        ui.sign_in_password(EMAIL, PASSWORD);
        ui.open("/my-keys");
        ui.click("[data-test=my-key-laptop]");
        ui.wait_visible("#my-key-rename-form");
        // The server refuses a name with a space.
        ui.fill("#my-key-rename-form input[name=name]", "no spaces");
        ui.hold_next("PATCH", &path);
        ui.click("#my-key-rename-form button[type=submit]");
        ui.wait_visible("#my-key-rename-form button[disabled]");
        ui.click("#drawer-close");
        ui.click("[data-test=my-key-laptop]");
        ui.wait_visible("#my-key-rename-form button[disabled]");
        ui.release_held();
        ui.wait_text("#my-key-rename-error", "must be letters");
        ui.wait_visible("#my-key-rename-form button:not([disabled])");
        assert_eq!(
            ui.eval(
                "() => document.querySelector('#my-key-rename-form input').value",
                json!(null)
            ),
            json!("no spaces")
        );
        assert_eq!(ui.text("#drawer-title"), "laptop");
    })
    .await;
    if !ran {
        return;
    }
    assert!(key_named(&server, "laptop").await.is_some());
}

/// Issue #1271: a rename succeeds and its list read answers late; a newer
/// rename of the same key is refused. The older list answer, released after
/// the refusal, must not redraw the drawer over the reason and the typed
/// name, and the drawer shows the name the first rename left.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_older_renames_late_list_read_never_erases_a_newer_refusal() {
    let server = login_server().await;
    member(&server, Access::Write).await;
    alices_key(&server, "laptop").await;
    let path = format!(
        "/me/keys/{}",
        key_named(&server, "laptop").await.expect("the key").id
    );
    let ran = drive(console_base(&server), move |ui| {
        ui.sign_in_password(EMAIL, PASSWORD);
        ui.open("/my-keys");
        ui.click("[data-test=my-key-laptop]");
        ui.wait_visible("#my-key-rename-form");
        ui.fill("#my-key-rename-form input[name=name]", "desk");
        ui.hold_answer("GET", "/api/v1/me/keys", || {
            ui.click("#my-key-rename-form button[type=submit]");
        });
        ui.wait_text("#toasts", "Renamed laptop to desk");
        // The newer rename is refused: its reason and name are drawn.
        ui.fail_next("PATCH", &path, 409, "shelf refused by the test");
        ui.fill("#my-key-rename-form input[name=name]", "shelf");
        ui.click("#my-key-rename-form button[type=submit]");
        ui.wait_text("#my-key-rename-error", "shelf refused by the test");
        ui.release_held();
        // The older answer has drawn the table; the drawer keeps both.
        ui.wait_text("[data-test=my-key-desk]", "desk");
        ui.wait_text("#drawer-title", "desk");
        ui.wait_text("#my-key-rename-error", "shelf refused by the test");
        assert_eq!(
            ui.eval(
                "() => document.querySelector('#my-key-rename-form input').value",
                json!(null)
            ),
            json!("shelf"),
            "the older rename's list read erased the typed name"
        );
    })
    .await;
    if !ran {
        return;
    }
    assert!(key_named(&server, "desk").await.is_some());
}

/// Issue #385: a rename succeeds and its list read answers late; a newer
/// rename of the same key settles and is drawn. The older rename's redraw,
/// released now, must not draw its older name over the newer one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_older_renames_late_list_read_never_redraws_over_a_newer_rename() {
    let server = login_server().await;
    member(&server, Access::Write).await;
    alices_key(&server, "laptop").await;
    let ran = drive(console_base(&server), |ui| {
        ui.sign_in_password(EMAIL, PASSWORD);
        ui.open("/my-keys");
        ui.click("[data-test=my-key-laptop]");
        ui.wait_visible("#my-key-rename-form");
        ui.fill("#my-key-rename-form input[name=name]", "desk");
        ui.hold_answer("GET", "/api/v1/me/keys", || {
            ui.click("#my-key-rename-form button[type=submit]");
        });
        ui.wait_text("#toasts", "Renamed laptop to desk");
        // Meanwhile the same drawer renames the key again, and is drawn.
        ui.fill("#my-key-rename-form input[name=name]", "shelf");
        ui.click("#my-key-rename-form button[type=submit]");
        ui.wait_text("#drawer-title", "shelf");
        // The older rename's late list answer must not redraw the drawer
        // under the older name.
        ui.release_held();
        let title = ui.text("#drawer-title");
        assert_eq!(title, "shelf", "the older rename redrew the drawer");
    })
    .await;
    if !ran {
        return;
    }
    assert!(key_named(&server, "shelf").await.is_some());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_my_keys_page_says_so_to_a_key() {
    let server = login_server().await;
    let key = server
        .key("console-reader", Access::Read, &["main"], Some("main"))
        .await;
    drive(console_base(&server), move |ui| {
        ui.login(&key);
        // A key has no account: the group is hidden and the pages explain.
        assert!(!ui.page.is_visible("a[data-nav=my-keys]").expect("visible"));
        ui.open("/my-keys");
        ui.wait_text("#my-keys-denied", "signed in with their account");
        assert!(!ui.page.is_visible("#my-key-new").expect("visible"));
        // The API refuses a key its self-service routes too.
        assert_eq!(
            ui.eval(
                "async (key) => (await fetch('/api/v1/me/keys', \
                 { headers: { Authorization: `Bearer ${key}` } })).status",
                json!(key)
            ),
            json!(403)
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_member_sees_when_each_grant_was_last_active() {
    let server = login_server().await;
    member(&server, Access::Write).await;
    let grant = alices_grant(&server).await;
    // A token issued two days ago (recent, so the poll loop's idle
    // revocation leaves the grant alone), then a newer one: the newest
    // issue time is the grant's last activity (issue #269).
    let older = okf_mcp::clock::format_timestamp(Utc::now() - chrono::TimeDelta::days(3));
    let newest = okf_mcp::clock::format_timestamp(Utc::now() - chrono::TimeDelta::days(2));
    for (byte, issued) in [(1_u8, &older), (2_u8, &newest)] {
        sqlx::query(
            "INSERT INTO oauth_tokens \
             (sha256, grant_id, kind, family_id, resource, created_at, expires_at) \
             VALUES ($1, $2, 'refresh', 'family-1', 'https://okf.example.com/mcp', \
                     $3::timestamptz, $3::timestamptz + interval '30 days')",
        )
        .bind([byte; 32].as_slice())
        .bind(&grant)
        .bind(issued)
        .execute(&server.db.pool)
        .await
        .expect("insert a token");
    }
    drive(console_base(&server), move |ui| {
        ui.sign_in_password(EMAIL, PASSWORD);
        ui.open("/my-grants");
        ui.wait_text("[data-test=my-grant-example-client]", "Example Client");
        // The page shows times in the browser's locale: ask it for the
        // spelling it gives the newest token's.
        let shown = ui.eval("(iso) => new Date(iso).toLocaleString()", json!(newest));
        let shown = shown.as_str().expect("a string").to_string();
        assert_eq!(
            ui.wait_text("[data-test=my-grant-active-example-client]", &shown),
            shown
        );
        ui.click("[data-test=my-grant-example-client]");
        ui.wait_text("#drawer dl.facts", &format!("Last active{shown}"));
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_member_revokes_an_oauth_grant() {
    let server = login_server().await;
    member(&server, Access::Write).await;
    let grant = alices_grant(&server).await;
    let pool = server.db.pool.clone();
    let app = Arc::clone(&server.app);
    // The journey runs on a blocking thread; this handle lets it run the
    // admin's change on the test's runtime mid-session.
    let runtime = tokio::runtime::Handle::current();
    let ran = drive(console_base(&server), move |ui| {
        ui.sign_in_password(EMAIL, PASSWORD);
        // Signed in with main in her ceiling, then an admin takes it away:
        // the page compares with the ceiling /me gives now.
        runtime.block_on(async {
            crate::support::server::applied(&app, async {
                ceiling::unentitle(&pool, "alice", "main", &AuditActor::cli(), Utc::now())
                    .await
                    .expect("take main away");
            })
            .await;
        });
        ui.open("/my-grants");
        ui.wait_text("[data-test=my-grant-example-client]", "Example Client");
        ui.wait_text(
            "#my-grants-table tr:has([data-test=my-grant-example-client]) td:nth-child(2)",
            "(outside your ceiling now)",
        );
        ui.click("[data-test=my-grant-example-client]");
        ui.wait_text("#drawer dl.facts", "your consent");
        ui.click("#my-grant-revoke");
        ui.click("#confirm-ok");
        ui.wait_text("#toasts", "Revoked the grant for Example Client");
        ui.wait_hidden("[data-test=my-grant-example-client]");
    })
    .await;
    if !ran {
        return;
    }
    let record = key_rows::list(&server.db.pool)
        .await
        .expect("list keys")
        .into_iter()
        .find(|record| record.id == grant)
        .expect("the grant");
    assert!(record.revoked_at.is_some());
}

/// Records the consent behind alice's grant `grant`, naming `main` (read),
/// so the page's Remembered clients lists "Example Client".
async fn remember_alices_client(server: &TestServer, grant: &str) {
    sqlx::query(
        "INSERT INTO oauth_consents \
             (user_id, client_id, fingerprint, catalogs, created_at, last_used_at) \
         SELECT u.id, k.client_id, $2, 1, now(), now() \
         FROM users u, api_keys k WHERE u.name = 'alice' AND k.id = $1",
    )
    .bind(grant)
    .bind(vec![7_u8; 32])
    .execute(&server.db.pool)
    .await
    .expect("remember the client");
    sqlx::query(
        "INSERT INTO oauth_consent_catalogs (consent_id, catalog_id, access) \
         SELECT c.id, k.id, 'read' FROM oauth_consents c, catalogs k WHERE k.name = 'main'",
    )
    .execute(&server.db.pool)
    .await
    .expect("name its catalog");
}

/// Issue #1521: Remembered clients lists the consent behind alice's grant,
/// Cancel on the confirm dialog changes nothing, and Forget revokes the
/// grant, deletes the consent and redraws both lists.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_member_forgets_a_remembered_client() {
    let server = login_server().await;
    member(&server, Access::Write).await;
    let grant = alices_grant(&server).await;
    remember_alices_client(&server, &grant).await;
    let ran = drive(console_base(&server), |ui| {
        ui.sign_in_password(EMAIL, PASSWORD);
        ui.open("/my-grants");
        ui.wait_text("#my-consents-table", "Example Client (client.example.com)");
        ui.wait_text("#my-consents-table", "main (read)");
        ui.click("[data-test=\"forget-client.example.com\"]");
        ui.wait_text(".confirm", "Every grant you gave this client is revoked");
        ui.click("#confirm-cancel");
        ui.wait_visible("[data-test=my-grant-example-client]");
        ui.click("[data-test=\"forget-client.example.com\"]");
        ui.click("#confirm-ok");
        ui.wait_text(
            "#toasts",
            "Forgot Example Client (client.example.com); revoked 1 grant(s).",
        );
        ui.wait_text("#my-consents-table", "No remembered clients.");
        ui.wait_hidden("[data-test=my-grant-example-client]");
    })
    .await;
    if !ran {
        return;
    }
    let record = key_rows::list(&server.db.pool)
        .await
        .expect("list keys")
        .into_iter()
        .find(|record| record.id == grant)
        .expect("the grant");
    assert!(record.revoked_at.is_some());
    let left: i64 = sqlx::query_scalar("SELECT count(*) FROM oauth_consents")
        .fetch_one(&server.db.pool)
        .await
        .expect("count the consents");
    assert_eq!(left, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_member_edits_an_oauth_grants_catalog_level_and_the_store_has_it() {
    let server = login_server().await;
    member(&server, Access::Write).await;
    let grant = alices_grant(&server).await;
    let ran = drive(console_base(&server), |ui| {
        ui.sign_in_password(EMAIL, PASSWORD);
        ui.open("/my-grants");
        ui.wait_text("[data-test=my-grant-example-client]", "Example Client");
        ui.click("[data-test=my-grant-example-client]");
        // The editor lists the ceiling, with the grant's catalogs ticked.
        ui.wait_visible("[data-test=my-grant-catalog-main]");
        ui.wait_checked("#my-grant-form input[value=main]");
        ui.select("#my-grant-form select[name=level-main]", "write");
        ui.click("#my-grant-save");
        ui.wait_text("#toasts", "Saved. The client sees it on its next request.");
        // The list behind the drawer shows the level the server stored.
        ui.wait_text(
            "#my-grants-table tr:has([data-test=my-grant-example-client]) td:nth-child(2)",
            "write",
        );
    })
    .await;
    if !ran {
        return;
    }
    let level: String = sqlx::query_scalar(
        "SELECT COALESCE(g.access, k.access) FROM api_keys k \
         JOIN key_catalogs g ON g.key_id = k.id JOIN catalogs c ON c.id = g.catalog_id \
         WHERE k.id = $1 AND c.name = 'main'",
    )
    .bind(&grant)
    .fetch_one(&server.db.pool)
    .await
    .expect("the grant's level on main");
    assert_eq!(level, "write");
}

/// Issue #1475: a catalog edit held in flight while the grant's drawer is
/// closed and opened again settles in the drawer shown now.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_grant_edit_settles_in_a_reopened_drawer() {
    let server = login_server().await;
    member(&server, Access::Write).await;
    let grant = alices_grant(&server).await;
    let path = format!("/me/grants/{grant}/catalogs");
    let ran = drive(console_base(&server), move |ui| {
        ui.sign_in_password(EMAIL, PASSWORD);
        ui.open("/my-grants");
        ui.click("[data-test=my-grant-example-client]");
        ui.wait_checked("#my-grant-form input[value=main]");
        ui.select("#my-grant-form select[name=level-main]", "write");
        ui.hold_next("PUT", &path);
        ui.click("#my-grant-save");
        // The drawer covers the rows: close it to reach the grant again.
        ui.click("#drawer-close");
        ui.wait_hidden("#drawer");
        ui.click("[data-test=my-grant-example-client]");
        ui.wait_checked("#my-grant-form input[value=main]");
        ui.poll_eval(
            "() => document.querySelector('#my-grant-form select[name=level-main]').value === 'read'",
        );
        ui.release_held();
        ui.wait_text("#toasts", "Saved. The client sees it on its next request.");
        // The drawer shown now is drawn again from the saved answer.
        ui.poll_eval(
            "() => document.querySelector('#my-grant-form select[name=level-main]').value === 'write'",
        );
    })
    .await;
    if !ran {
        return;
    }
    let level: String = sqlx::query_scalar(
        "SELECT COALESCE(g.access, k.access) FROM api_keys k \
         JOIN key_catalogs g ON g.key_id = k.id JOIN catalogs c ON c.id = g.catalog_id \
         WHERE k.id = $1 AND c.name = 'main'",
    )
    .bind(&grant)
    .fetch_one(&server.db.pool)
    .await
    .expect("the grant's level on main");
    assert_eq!(level, "write");
}

/// Issue #1475: a grant's revoke held in flight closes the drawer opened
/// again meanwhile, which would otherwise still offer Revoke.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_grant_revoke_settles_in_a_reopened_drawer() {
    let server = login_server().await;
    member(&server, Access::Write).await;
    let grant = alices_grant(&server).await;
    let path = format!("/me/grants/{grant}");
    let ran = drive(console_base(&server), move |ui| {
        ui.sign_in_password(EMAIL, PASSWORD);
        ui.open("/my-grants");
        ui.click("[data-test=my-grant-example-client]");
        ui.wait_visible("#my-grant-revoke");
        ui.hold_next("DELETE", &path);
        ui.click("#my-grant-revoke");
        ui.click("#confirm-ok");
        ui.click("#drawer-close");
        ui.wait_hidden("#drawer");
        ui.click("[data-test=my-grant-example-client]");
        ui.wait_visible("#my-grant-revoke");
        ui.release_held();
        ui.wait_text("#toasts", "Revoked the grant for Example Client");
        ui.wait_hidden("#drawer");
    })
    .await;
    if !ran {
        return;
    }
    let revoked: bool =
        sqlx::query_scalar("SELECT revoked_at IS NOT NULL FROM api_keys WHERE id = $1")
            .bind(&grant)
            .fetch_one(&server.db.pool)
            .await
            .expect("the grant's row");
    assert!(revoked);
}

/// Issue #1546: a grant edit held in flight while the user leaves My grants
/// and comes back settles by reading the list of the page they came back to,
/// which was read before the edit, so its table shows the new level.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_grant_edit_settling_after_leaving_and_returning_updates_the_table() {
    let server = login_server().await;
    member(&server, Access::Write).await;
    let grant = alices_grant(&server).await;
    let path = format!("/me/grants/{grant}/catalogs");
    let ran = drive(console_base(&server), move |ui| {
        ui.sign_in_password(EMAIL, PASSWORD);
        ui.open("/my-grants");
        ui.click("[data-test=my-grant-example-client]");
        ui.wait_checked("#my-grant-form input[value=main]");
        ui.select("#my-grant-form select[name=level-main]", "write");
        ui.hold_next("PUT", &path);
        ui.click("#my-grant-save");
        ui.open("/my-keys");
        ui.wait_visible("#my-keys-table");
        ui.open("/my-grants");
        ui.wait_text(
            "#my-grants-table tr:has([data-test=my-grant-example-client]) td:nth-child(2)",
            "read",
        );
        ui.release_held();
        ui.wait_text("#toasts", "Saved. The client sees it on its next request.");
        ui.wait_text(
            "#my-grants-table tr:has([data-test=my-grant-example-client]) td:nth-child(2)",
            "write",
        );
    })
    .await;
    if !ran {
        return;
    }
    let level: String = sqlx::query_scalar(
        "SELECT COALESCE(g.access, k.access) FROM api_keys k \
         JOIN key_catalogs g ON g.key_id = k.id JOIN catalogs c ON c.id = g.catalog_id \
         WHERE k.id = $1 AND c.name = 'main'",
    )
    .bind(&grant)
    .fetch_one(&server.db.pool)
    .await
    .expect("the grant's level on main");
    assert_eq!(level, "write");
}

/// Issue #1546: a grant revoke held in flight while the user leaves My grants
/// and comes back settles by reading the list of the page they came back to,
/// so its table no longer lists the grant.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_grant_revoke_settling_after_leaving_and_returning_updates_the_table() {
    let server = login_server().await;
    member(&server, Access::Write).await;
    let grant = alices_grant(&server).await;
    let path = format!("/me/grants/{grant}");
    let ran = drive(console_base(&server), move |ui| {
        ui.sign_in_password(EMAIL, PASSWORD);
        ui.open("/my-grants");
        ui.click("[data-test=my-grant-example-client]");
        ui.wait_visible("#my-grant-revoke");
        ui.hold_next("DELETE", &path);
        ui.click("#my-grant-revoke");
        ui.click("#confirm-ok");
        ui.open("/my-keys");
        ui.wait_visible("#my-keys-table");
        ui.open("/my-grants");
        ui.wait_visible("[data-test=my-grant-example-client]");
        ui.release_held();
        ui.wait_text("#toasts", "Revoked the grant for Example Client");
        ui.wait_text_gone("#my-grants-table", "Example Client");
    })
    .await;
    if !ran {
        return;
    }
    let revoked: bool =
        sqlx::query_scalar("SELECT revoked_at IS NOT NULL FROM api_keys WHERE id = $1")
            .bind(&grant)
            .fetch_one(&server.db.pool)
            .await
            .expect("the grant's row");
    assert!(revoked);
}

/// Issue #1546: Forgetting a client, held in flight while the user leaves
/// My grants and comes back, redraws both lists of the page they came back
/// to. A regression guard: the old code reached that page through
/// module-level reloads too.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_forget_settling_after_leaving_and_returning_updates_both_lists() {
    let server = login_server().await;
    member(&server, Access::Write).await;
    let grant = alices_grant(&server).await;
    remember_alices_client(&server, &grant).await;
    let consent: String = sqlx::query_scalar("SELECT id::text FROM oauth_consents")
        .fetch_one(&server.db.pool)
        .await
        .expect("the consent");
    let path = format!("/me/consents/{consent}");
    let ran = drive(console_base(&server), move |ui| {
        ui.sign_in_password(EMAIL, PASSWORD);
        ui.open("/my-grants");
        ui.wait_text("#my-consents-table", "Example Client (client.example.com)");
        ui.hold_next("DELETE", &path);
        ui.click("[data-test=\"forget-client.example.com\"]");
        ui.click("#confirm-ok");
        ui.open("/my-keys");
        ui.wait_visible("#my-keys-table");
        ui.open("/my-grants");
        ui.wait_text("#my-consents-table", "Example Client (client.example.com)");
        ui.wait_visible("[data-test=my-grant-example-client]");
        ui.release_held();
        ui.wait_text("#toasts", "Forgot Example Client (client.example.com)");
        ui.wait_text("#my-consents-table", "No remembered clients.");
        ui.wait_hidden("[data-test=my-grant-example-client]");
    })
    .await;
    if !ran {
        return;
    }
    let left: i64 = sqlx::query_scalar("SELECT count(*) FROM oauth_consents")
        .fetch_one(&server.db.pool)
        .await
        .expect("count the consents");
    assert_eq!(left, 0);
}

/// Issue #1546: Forgetting a client, held in flight while the user leaves
/// My grants for good, settles without reading either list: no My grants
/// page is on screen. The check looks at the page's resource timings for
/// reads started after the release, after a settle window; a read slower
/// than that window would go unseen.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_forget_settling_after_leaving_reads_no_list() {
    let server = login_server().await;
    member(&server, Access::Write).await;
    let grant = alices_grant(&server).await;
    remember_alices_client(&server, &grant).await;
    let consent: String = sqlx::query_scalar("SELECT id::text FROM oauth_consents")
        .fetch_one(&server.db.pool)
        .await
        .expect("the consent");
    let path = format!("/me/consents/{consent}");
    let ran = drive(console_base(&server), move |ui| {
        ui.sign_in_password(EMAIL, PASSWORD);
        ui.open("/my-grants");
        ui.wait_text("#my-consents-table", "Example Client (client.example.com)");
        ui.hold_next("DELETE", &path);
        ui.click("[data-test=\"forget-client.example.com\"]");
        ui.click("#confirm-ok");
        ui.open("/my-keys");
        ui.wait_visible("#my-keys-table");
        let mark = ui.eval("() => performance.now()", serde_json::json!(null));
        ui.release_held();
        ui.wait_text("#toasts", "Forgot Example Client (client.example.com)");
        // Let a read that should not happen start and show in the timings.
        std::thread::sleep(std::time::Duration::from_millis(1500));
        let reads = ui.eval(
            "(mark) => performance.getEntriesByType('resource').filter(entry => \
                entry.startTime > mark && ['/me/consents', '/me/grants'] \
                    .some(path => new URL(entry.name).pathname.endsWith(path))).length",
            mark,
        );
        assert_eq!(
            reads,
            serde_json::json!(0),
            "a settled Forget read a list with no My grants page on screen"
        );
    })
    .await;
    if !ran {
        return;
    }
    let left: i64 = sqlx::query_scalar("SELECT count(*) FROM oauth_consents")
        .fetch_one(&server.db.pool)
        .await
        .expect("count the consents");
    assert_eq!(left, 0);
}

/// PR #1574 review: Forget's own consents read is held while the user leaves
/// My grants; once it answers, no grants read follows, as no My grants page
/// is on screen. Resource timings after a settle window show it, so a read
/// that starts later than the window would go unseen.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_forget_whose_consents_read_settles_after_leaving_reads_no_grants() {
    let server = login_server().await;
    member(&server, Access::Write).await;
    let grant = alices_grant(&server).await;
    remember_alices_client(&server, &grant).await;
    let ran = drive(console_base(&server), move |ui| {
        ui.sign_in_password(EMAIL, PASSWORD);
        ui.open("/my-grants");
        ui.wait_text("#my-consents-table", "Example Client (client.example.com)");
        ui.hold_next("GET", "/me/consents");
        ui.click("[data-test=\"forget-client.example.com\"]");
        ui.click("#confirm-ok");
        ui.wait_text("#toasts", "Forgot Example Client (client.example.com)");
        ui.poll_eval("() => window.heldMatches >= 1");
        ui.open("/my-keys");
        ui.wait_visible("#my-keys-table");
        let mark = ui.eval("() => performance.now()", serde_json::json!(null));
        ui.release_held();
        // Let a read that should not happen start and show in the timings.
        std::thread::sleep(std::time::Duration::from_millis(1500));
        let reads = ui.eval(
            "(mark) => performance.getEntriesByType('resource').filter(entry => \
                entry.startTime > mark \
                && new URL(entry.name).pathname.endsWith('/me/grants')).length",
            mark,
        );
        assert_eq!(
            reads,
            serde_json::json!(0),
            "a settled Forget read the grants with no My grants page on screen"
        );
    })
    .await;
    if !ran {
        return;
    }
    let left: i64 = sqlx::query_scalar("SELECT count(*) FROM oauth_consents")
        .fetch_one(&server.db.pool)
        .await
        .expect("count the consents");
    assert_eq!(left, 0);
}

/// Gives `count` catalogs (`c00001`...) to alice's personal team by SQL,
/// each at the default `member_access` (write): a ceiling larger than one
/// page of the console's pickers (issue #736).
pub(crate) async fn seed_alices_catalogs(server: &TestServer, count: i64) {
    sqlx::query(
        "INSERT INTO catalogs (name, description, created_at, owner_team_id) \
         SELECT 'c' || lpad(n::text, 5, '0'), '', now(), \
                (SELECT id FROM teams WHERE name = 'alice') \
         FROM generate_series(1, $1) AS n",
    )
    .bind(count)
    .execute(&server.db.pool)
    .await
    .expect("seed alice's catalogs");
}

/// Issue #736: New key's picker reads the ceiling a page at a time with a
/// Find box; a catalog ticked under one Find stays chosen under another,
/// and the key is created with both, at their levels, and the default.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_member_picks_key_catalogs_across_finds() {
    let server = login_server().await;
    member(&server, Access::Write).await;
    seed_alices_catalogs(&server, 150).await;
    let ran = drive(console_base(&server), |ui| {
        ui.sign_in_password(EMAIL, PASSWORD);
        ui.open("/my-keys");
        ui.wait_text("#my-keys-note", "0 of 20");
        ui.click("#my-key-new");
        // A page, not the whole ceiling: Load more continues it.
        ui.wait_visible("#my-key-form input[name=catalog][value=c00001]");
        ui.wait_visible("#my-key-ceiling-more");
        assert!(!ui.present("#my-key-form input[name=catalog][value=main]"));
        ui.fill("#my-key-form input[name=name]", "picked");
        ui.fill("#my-key-ceiling-find", "c0014");
        ui.wait_visible("#my-key-form input[name=catalog][value=c00140]");
        ui.click("#my-key-form input[name=catalog][value=c00140]");
        ui.select("#my-key-form select[name=level-c00140]", "write");
        ui.fill("#my-key-ceiling-find", "ma");
        ui.wait_visible("#my-key-form input[name=catalog][value=main]");
        assert!(!ui.present("#my-key-form input[name=catalog][value=c00140]"));
        ui.click("#my-key-form input[name=catalog][value=main]");
        ui.wait_text("#my-key-chosen", "(write)");
        ui.wait_text("#my-key-chosen", "(read)");
        // Back under the first Find, the earlier tick is still shown.
        ui.fill("#my-key-ceiling-find", "c0014");
        ui.wait_visible("#my-key-form input[name=catalog][value=c00140]:checked");
        ui.select("#my-key-default", "c00140");
        ui.click("#my-key-form button[type=submit]");
        ui.wait_visible("#my-key-secret");
        ui.click("#my-key-secret-done");
        ui.wait_text("[data-test=my-key-picked]", "picked");
    })
    .await;
    if !ran {
        return;
    }
    let key = key_named(&server, "picked").await.expect("the key exists");
    assert_eq!(
        key.catalog_access,
        [
            ("c00140".to_string(), Access::Write),
            ("main".to_string(), Access::Read),
        ]
        .into_iter()
        .collect()
    );
    assert_eq!(key.default_catalog.as_deref(), Some("c00140"));
}

/// Review of PR #743: a catalog ticked at write, whose ceiling is lowered
/// to read while another Find is shown, comes back under its own Find at
/// read in the select and in what Create sends: the key is created at
/// read (no 422), without retoggling the checkbox.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_ticked_catalog_lowered_meanwhile_is_created_at_its_new_level() {
    let server = login_server().await;
    member(&server, Access::Write).await;
    seed_alices_catalogs(&server, 3).await;
    let pool = server.db.pool.clone();
    let app = Arc::clone(&server.app);
    // The journey runs on a blocking thread; this handle lets it run the
    // admin's change on the test's runtime mid-session.
    let runtime = tokio::runtime::Handle::current();
    let ran = drive(console_base(&server), move |ui| {
        ui.sign_in_password(EMAIL, PASSWORD);
        ui.open("/my-keys");
        ui.wait_text("#my-keys-note", "0 of 20");
        ui.click("#my-key-new");
        ui.wait_visible("#my-key-form input[name=catalog][value=main]");
        ui.fill("#my-key-form input[name=name]", "lowered");
        ui.click("#my-key-form input[name=catalog][value=main]");
        ui.select("#my-key-form select[name=level-main]", "write");
        ui.wait_text("#my-key-chosen", "(write)");
        ui.fill("#my-key-ceiling-find", "c0");
        ui.wait_visible("#my-key-form input[name=catalog][value=c00001]");
        // An admin lowers main to read while another Find is shown.
        runtime.block_on(async {
            crate::support::server::applied(&app, async {
                ceiling::entitle(
                    &pool,
                    &NewEntitlement {
                        user: "alice",
                        catalog: "main",
                        access: Access::Read,
                    },
                    &AuditActor::cli(),
                    Utc::now(),
                )
                .await
                .expect("lower main to read");
            })
            .await;
        });
        ui.fill("#my-key-ceiling-find", "ma");
        ui.wait_visible("#my-key-form input[name=catalog][value=main]:checked");
        assert_eq!(
            ui.eval(
                "() => [...document.querySelectorAll('#my-key-form select[name=level-main] option')] \
                 .map(option => option.value)",
                json!(null)
            ),
            json!(["read"])
        );
        ui.wait_text("#my-key-chosen", "(read)");
        ui.click("#my-key-form button[type=submit]");
        ui.wait_visible("#my-key-secret");
        ui.click("#my-key-secret-done");
        ui.wait_text("[data-test=my-key-lowered]", "lowered");
    })
    .await;
    if !ran {
        return;
    }
    let key = key_named(&server, "lowered").await.expect("the key exists");
    assert_eq!(
        key.catalog_access,
        [("main".to_string(), Access::Read)].into_iter().collect()
    );
}

/// Issue #665: the list read after revoking the first key answers late and
/// still lists the second key as active; the read after revoking the second
/// answers first and lists neither. The older answer, released now, must
/// not bring the revoked key back.
///
/// Issue #943: the older read also carries the account as it was then (no
/// key lifetime limit); an admin set a 30 day limit before the newer read.
/// The released older answer must not change what the New key form
/// offers: the newer account's 7 days and 30 days, not Never and the rest.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_older_list_read_that_answers_late_never_redraws_the_my_keys_table() {
    let server = login_server().await;
    member(&server, Access::Write).await;
    alices_key(&server, "laptop").await;
    alices_key(&server, "desk").await;
    let app = server.app.clone();
    let pool = server.db.pool.clone();
    // The journey runs on a blocking thread, which waits on the test's
    // runtime to change the limit mid-journey.
    let runtime = tokio::runtime::Handle::current();
    drive(console_base(&server), move |ui| {
        ui.sign_in_password(EMAIL, PASSWORD);
        ui.open("/my-keys");
        ui.wait_visible("[data-test=my-key-laptop]");
        ui.wait_visible("[data-test=my-key-desk]");
        ui.click("[data-test=my-key-laptop]");
        ui.hold_answer("GET", "/api/v1/me/keys", || {
            ui.wait_visible("#my-key-revoke");
            ui.click("#my-key-revoke");
            ui.click("#confirm-ok");
        });
        // The limit arrives after the older read took its account and
        // before the newer read takes its own.
        runtime.block_on(crate::support::server::applied(&app, async {
            settings::set(
                &pool,
                SettingKey::MaxKeyLifetime,
                "30d",
                &AuditActor::cli(),
                Utc::now(),
            )
            .await
            .expect("limit key lifetimes to 30 days");
        }));
        ui.click("[data-test=my-key-desk]");
        ui.wait_visible("#my-key-revoke");
        ui.click("#my-key-revoke");
        ui.click("#confirm-ok");
        ui.wait_text_gone("#my-keys-table", "desk");
        // The older answer must not replace the newer table.
        ui.release_held();
        assert!(
            !ui.present("[data-test=my-key-desk]"),
            "the older read redrew the my keys table"
        );
        // Nor the account the New key form offers its expiries from.
        ui.click("#my-key-new");
        ui.wait_visible("#my-key-form");
        assert_eq!(
            ui.eval(
                "() => [...document.querySelectorAll('#my-key-form select[name=expires_in] option')] \
                 .map(option => option.value)",
                json!(null)
            ),
            json!(["7d", "longest"]),
            "the older read's account reached the New key form"
        );
    })
    .await;
}

/// Issue #665: the same for My grants: the older read, released late, still
/// lists the second grant as active and must not bring it back.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_older_list_read_that_answers_late_never_redraws_the_my_grants_table() {
    let server = login_server().await;
    member(&server, Access::Write).await;
    alices_grant(&server).await;
    alices_grant_for(&server, "Other Client", "other-client").await;
    drive(console_base(&server), |ui| {
        ui.sign_in_password(EMAIL, PASSWORD);
        ui.open("/my-grants");
        ui.wait_visible("[data-test=my-grant-example-client]");
        ui.wait_visible("[data-test=my-grant-other-client]");
        ui.click("[data-test=my-grant-example-client]");
        ui.hold_answer("GET", "/api/v1/me/grants", || {
            ui.wait_visible("#my-grant-revoke");
            ui.click("#my-grant-revoke");
            ui.click("#confirm-ok");
        });
        ui.click("[data-test=my-grant-other-client]");
        ui.wait_visible("#my-grant-revoke");
        ui.click("#my-grant-revoke");
        ui.click("#confirm-ok");
        ui.wait_text_gone("#my-grants-table", "Other Client");
        // The older answer must not replace the newer table.
        ui.release_held();
        assert!(
            !ui.present("[data-test=my-grant-other-client]"),
            "the older read redrew the my grants table"
        );
    })
    .await;
}

/// Issue #1081: My keys pages its keys, says how many it has counted while
/// more follow, and counts them all once the rest are loaded.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn my_keys_loads_more_and_counts_what_it_has_loaded() {
    let server = login_server().await;
    member(&server, Access::Write).await;
    settings::set(
        &server.db.pool,
        SettingKey::MaxKeysPerUser,
        "200",
        &AuditActor::cli(),
        Utc::now(),
    )
    .await
    .expect("raise the key limit");
    for index in 0..105 {
        alices_key(&server, &format!("k{index:03}")).await;
    }
    drive(console_base(&server), |ui| {
        let count = || {
            ui.eval(
                "() => document.querySelectorAll('[data-test^=my-key-k]').length",
                json!(null),
            )
        };
        ui.sign_in_password(EMAIL, PASSWORD);
        ui.open("/my-keys");
        ui.wait_text("[data-test=my-key-k000]", "k000");
        ui.wait_visible("#my-keys-more");
        assert_eq!(count(), json!(100), "one page drawn");
        ui.wait_text("#my-keys-note", "At least 100 of 200 keys in use");

        ui.click("#my-keys-more");
        ui.wait_text("[data-test=my-key-k104]", "k104");
        ui.wait_hidden("#my-keys-more");
        assert_eq!(count(), json!(105), "the rest appended once");
        ui.wait_text("#my-keys-note", "105 of 200 keys in use.");
    })
    .await;
}

/// Issue #1081: My grants pages its grants the same way.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn my_grants_loads_more_grants_a_page_at_a_time() {
    let server = login_server().await;
    member(&server, Access::Write).await;
    // One grant makes the client; the rest are rows of that client.
    alices_grant_for(&server, "Example Client", "g000").await;
    sqlx::query(
        "INSERT INTO api_keys \
             (name, access, all_catalogs, actor, created_at, kind, client_id, user_id) \
         SELECT 'g' || lpad(n::text, 3, '0'), 'read', false, 'Example Client', now(), 'oauth', \
                g.client_id, g.user_id \
         FROM api_keys g, generate_series(1, 104) AS n WHERE g.name = 'g000'",
    )
    .execute(&server.db.pool)
    .await
    .expect("insert grants");
    drive(console_base(&server), |ui| {
        let count = || {
            ui.eval(
                "() => document.querySelectorAll('[data-test^=my-grant-g]').length",
                json!(null),
            )
        };
        ui.sign_in_password(EMAIL, PASSWORD);
        ui.open("/my-grants");
        ui.wait_text("[data-test=my-grant-g000]", "Example Client");
        ui.wait_visible("#my-grants-more");
        assert_eq!(count(), json!(100), "one page drawn");

        ui.click("#my-grants-more");
        ui.wait_visible("[data-test=my-grant-g104]");
        ui.wait_hidden("#my-grants-more");
        assert_eq!(count(), json!(105), "the rest appended once");
    })
    .await;
}
