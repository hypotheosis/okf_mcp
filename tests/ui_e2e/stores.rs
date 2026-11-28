//! The Stores page (issue #1031): the list with each store's location,
//! credential reference and counts, Add store (a success, and a connection
//! check the server refuses), Set default, Pin and Unpin; what an admin that
//! does not reach every catalog sees. No credential value reaches the page.

use chrono::Utc;
use okf_mcp::config::Config;
use okf_mcp::labels::DisplayName;
use okf_mcp::store::audit::AuditActor;
use okf_mcp::store::keys::Access;
use okf_mcp::store::stores::{self as store_rows, CredentialKind, StoreLocation, StoreRow};
use okf_mcp::store::teams::{self, NewTeam};
use okf_mcp::stores::StoreName;
use serde_json::json;

use crate::support::pg::STORE_PASSWORD_VAR;
use crate::support::server::{files, TestServer, OWNER};
use crate::ui_e2e::harness::drive;

/// A server with the team `family`.
async fn server() -> TestServer {
    let server = TestServer::start(
        vec![("main", files(&[("index.md", "# Main\n")]))],
        Config::default(),
    )
    .await;
    let new = NewTeam {
        name: "family",
        display_name: &DisplayName::default(),
        owner: OWNER,
    };
    teams::create(&server.db.pool, &new, &AuditActor::cli(), Utc::now())
        .await
        .expect("create the team");
    server
}

/// The host and port of the test database server, as a store row names them.
fn server_address(server: &TestServer) -> (String, u16) {
    let options = server.db.pool.connect_options();
    (options.get_host().to_string(), options.get_port())
}

/// Registers a new store database as the store `name`, with the `env`
/// credential the harness provides.
///
/// # Panics
/// If the database cannot be made or the store cannot be added.
async fn register(server: &TestServer, name: &str) {
    let database = server.db.extra_store_database(name).await;
    let (host, port) = server_address(server);
    let row = StoreRow {
        name: StoreName::parse(name).expect("a store name"),
        location: StoreLocation::Host {
            host,
            port,
            database,
            credential_kind: CredentialKind::Env,
            credential_ref: STORE_PASSWORD_VAR.to_string(),
        },
    };
    store_rows::add(
        &server.db.pool,
        server.app.stores(),
        row,
        &AuditActor::cli(),
        Utc::now(),
    )
    .await
    .expect("add the store");
}

/// The password the harness set for its stores' `env` credential.
fn store_password() -> String {
    let password = std::env::var(STORE_PASSWORD_VAR).expect("the harness sets the password");
    assert!(!password.is_empty());
    password
}

/// Everything the page shows or holds, except each store's location cell
/// (a database's name may legitimately contain the password's letters): the
/// text, the value of every field and every attribute.
const EVERYTHING_SHOWN: &str = "() => { \
    const page = document.documentElement.cloneNode(true); \
    page.querySelectorAll('[data-test^=store-location-]').forEach(el => el.remove()); \
    const attributes = [...page.querySelectorAll('*')] \
        .flatMap(el => [...el.attributes].map(attribute => attribute.value)); \
    const fields = [...document.querySelectorAll('input, textarea')].map(el => el.value); \
    return [page.textContent, ...attributes, ...fields].join(' '); }";

/// The store `name` as the database lists it.
async fn summary(server: &TestServer, name: &str) -> store_rows::StoreSummary {
    store_rows::summaries(&server.db.pool)
        .await
        .expect("list the stores")
        .into_iter()
        .find(|summary| summary.row.name.as_str() == name)
        .expect("the store is listed")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_list_shows_each_store_and_never_a_credential() {
    let server = server().await;
    register(&server, "acme").await;
    let password = store_password();
    let admin = server.key("console-admin", Access::Admin, &[], None).await;
    let (_, port) = server_address(&server);
    let shown = password.clone();
    drive(server.base.clone(), move |ui| {
        ui.login(&admin);
        ui.click("a[data-nav=stores]");
        ui.wait_visible("[data-test=store-name-acme]");
        ui.wait_text("[data-test=store-flag-main]", "default");
        // `main` is the account database, or (`OKF_TEST_STORE=separate`) a
        // store of its own: its location is drawn either way.
        ui.wait_visible("[data-test=store-location-main]");
        ui.wait_text("[data-test=store-location-acme]", &format!(":{port}/"));
        // The reference is shown, kind and name.
        ui.wait_text("[data-test=store-credential-acme]", "env");
        ui.wait_text("[data-test=store-credential-acme]", STORE_PASSWORD_VAR);
        ui.wait_text("[data-test=store-catalogs-acme]", "0");
        ui.wait_text("[data-test=store-teams-acme]", "0 teams");
        ui.wait_text("[data-test=store-teams-main]", "0 teams");
        // The password is nowhere on the page: not in the text, a field or the markup.
        let page = ui.eval(EVERYTHING_SHOWN, json!(null));
        let page = page.as_str().expect("text");
        assert!(!page.contains(&shown), "the page shows the store password");
        assert!(page.contains("Never type the password here"));
        ui.assert_no_console_errors();
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_admin_adds_a_store_and_a_refused_check_echoes_nothing() {
    let server = server().await;
    let database = server.db.extra_store_database("beta").await;
    let (host, port) = server_address(&server);
    let admin = server.key("console-admin", Access::Admin, &[], None).await;
    drive(server.base.clone(), move |ui| {
        ui.login(&admin);
        ui.open("/stores");
        ui.wait_visible("[data-test=store-name-main]");
        // A store that cannot be reached: the reason shows, naming no host,
        // port, database or credential, and no store is added.
        ui.fill("#store-add-form input[name=name]", "lost");
        ui.fill("#store-add-form input[name=host]", "127.0.0.1");
        ui.fill("#store-add-form input[name=port]", "1");
        ui.fill(
            "#store-add-form input[name=database]",
            "no_such_database_xyz",
        );
        ui.select("#store-add-form select[name=credential_kind]", "env");
        ui.fill(
            "#store-add-form input[name=credential_ref]",
            "NO_SUCH_VARIABLE_FOR_THE_TEST",
        );
        ui.click("#store-add-form button[type=submit]");
        ui.wait_text("#store-add-error", "cannot be reached");
        ui.wait_visible("#store-add-error");
        for shown in [ui.text("#store-add-error"), ui.text("#toasts")] {
            for secret in [
                "127.0.0.1",
                "no_such_database_xyz",
                "NO_SUCH_VARIABLE_FOR_THE_TEST",
            ] {
                assert!(
                    !shown.contains(secret),
                    "the refusal echoes {secret}: {shown}"
                );
            }
        }
        assert!(!ui.present("[data-test=store-name-lost]"));
        // The corrected form is added, and the refusal goes.
        ui.fill("#store-add-form input[name=name]", "beta");
        ui.fill("#store-add-form input[name=host]", &host);
        ui.fill("#store-add-form input[name=port]", &port.to_string());
        ui.fill("#store-add-form input[name=database]", &database);
        ui.fill(
            "#store-add-form input[name=credential_ref]",
            STORE_PASSWORD_VAR,
        );
        ui.click("#store-add-form button[type=submit]");
        ui.wait_visible("[data-test=store-name-beta]");
        ui.wait_hidden("#store-add-error");
        ui.wait_text("#toasts", "Added store beta");
        ui.wait_text("[data-test=store-credential-beta]", STORE_PASSWORD_VAR);
        assert_eq!(
            ui.input_state("#store-add-form input[name=name]").1,
            "",
            "the form is cleared"
        );
    })
    .await;
    let added = summary(&server, "beta").await;
    assert!(!added.is_default);
    assert!(matches!(
        added.row.location,
        StoreLocation::Host {
            credential_kind: CredentialKind::Env,
            ..
        }
    ));
    assert!(!store_rows::summaries(&server.db.pool)
        .await
        .expect("list")
        .iter()
        .any(|summary| summary.row.name.as_str() == "lost"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_admin_sets_the_default_store() {
    let server = server().await;
    register(&server, "acme").await;
    let admin = server.key("console-admin", Access::Admin, &[], None).await;
    drive(server.base.clone(), move |ui| {
        ui.login(&admin);
        ui.open("/stores");
        ui.wait_visible("[data-test=store-flag-main]");
        ui.wait_visible("[data-test=store-set-default-main][disabled]");
        // Held, clicked twice and redrawn: one request goes out.
        let button = "[data-test=store-set-default-acme]";
        ui.hold_next("PUT", "/api/v1/settings/default_store");
        assert!(ui.click_twice(button));
        ui.mark(button);
        ui.click("#stores-refresh");
        ui.wait_redrawn(button);
        assert!(ui.click_twice(button), "the redrawn button is enabled");
        assert_eq!(ui.held_matches(), 1, "a second write was sent");
        ui.release_held();
        ui.wait_visible("[data-test=store-flag-acme]");
        ui.wait_hidden("[data-test=store-flag-main]");
        ui.wait_visible("[data-test=store-set-default-acme][disabled]");
        ui.wait_text("#toasts", "New catalogs now go on acme");
    })
    .await;
    assert!(summary(&server, "acme").await.is_default);
    assert!(!summary(&server, "main").await.is_default);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_admin_pins_and_unpins_a_team() {
    let server = server().await;
    register(&server, "acme").await;
    let admin = server.key("console-admin", Access::Admin, &[], None).await;
    drive(server.base.clone(), move |ui| {
        ui.login(&admin);
        ui.open("/stores");
        ui.wait_text("[data-test=store-pinned-acme]", "No team pinned");
        ui.wait_visible("[data-test=store-pin-acme][disabled]");
        ui.select("[data-test=store-pin-select-acme]", "family");
        ui.wait_visible("[data-test=store-pin-acme]:not([disabled])");
        ui.click("[data-test=store-pin-acme]");
        ui.wait_text("[data-test=store-teams-acme]", "1 team");
        ui.wait_visible("[data-test=store-unpin-acme-family]");
        ui.wait_text("#toasts", "to acme");
        ui.click("[data-test=store-unpin-acme-family]");
        ui.wait_text("[data-test=store-pinned-acme]", "No team pinned");
        ui.wait_text("[data-test=store-teams-acme]", "0 teams");
    })
    .await;
    assert!(summary(&server, "acme").await.pinned_team_names.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pin_the_server_refuses_keeps_its_reason_beside_the_table() {
    let server = server().await;
    register(&server, "acme").await;
    let admin = server.key("console-admin", Access::Admin, &[], None).await;
    drive(server.base.clone(), move |ui| {
        ui.login(&admin);
        ui.open("/stores");
        ui.wait_visible("[data-test=store-name-acme]");
        // The server refuses the pin (a team deleted elsewhere since the
        // page drew it): its reason stays beside the table, and the next
        // read still draws the controls.
        ui.select("[data-test=store-pin-select-acme]", "family");
        ui.fail_next("PUT", "/api/v1/teams/family/store", 404, "no such team");
        ui.click("[data-test=store-pin-acme]");
        ui.wait_text("#stores-error", "no such team");
        ui.wait_visible("[data-test=store-pin-acme]");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_admin_who_does_not_reach_every_catalog_sees_the_list_without_controls() {
    let server = server().await;
    register(&server, "acme").await;
    let scoped = server
        .key("console-scoped", Access::Admin, &["main"], Some("main"))
        .await;
    drive(server.base.clone(), move |ui| {
        ui.login(&scoped);
        ui.open("/stores");
        ui.wait_text("#stores-readonly", "every catalog");
        ui.wait_visible("[data-test=store-name-acme]");
        ui.wait_text("[data-test=store-flag-main]", "default");
        ui.wait_visible("[data-test=store-set-default-acme][disabled]");
        ui.wait_visible("[data-test=store-pin-acme][disabled]");
        ui.wait_visible("[data-test=store-pin-select-acme][disabled]");
        ui.wait_visible("#store-add-form button[type=submit][disabled]");
        ui.wait_visible("#store-add-form input[name=name][disabled]");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_add_form_cannot_change_while_its_request_is_held() {
    let server = server().await;
    let database = server.db.extra_store_database("gamma").await;
    let (host, port) = server_address(&server);
    let admin = server.key("console-admin", Access::Admin, &[], None).await;
    drive(server.base.clone(), move |ui| {
        ui.login(&admin);
        ui.open("/stores");
        ui.wait_visible("[data-test=store-name-main]");
        ui.fill("#store-add-form input[name=name]", "gamma");
        ui.fill("#store-add-form input[name=host]", &host);
        ui.fill("#store-add-form input[name=port]", &port.to_string());
        ui.fill("#store-add-form input[name=database]", &database);
        ui.fill(
            "#store-add-form input[name=credential_ref]",
            STORE_PASSWORD_VAR,
        );
        ui.hold_next("POST", "/api/v1/stores");
        ui.click("#store-add-form button[type=submit]");
        // While the check is held, every field and the kind select are
        // disabled (a disabled fieldset disables its controls), so nothing
        // can be typed for the reset on success to discard.
        ui.wait_visible("#store-add-fields[disabled]");
        assert_eq!(
            ui.eval(
                "() => [...document.querySelectorAll('#store-add-form input, \
                    #store-add-form select, #store-add-form button')] \
                    .every(el => el.matches(':disabled'))",
                json!(null)
            ),
            json!(true),
            "a control of the Add form is enabled during the write"
        );
        assert_eq!(ui.held_matches(), 1);
        ui.release_held();
        ui.wait_visible("[data-test=store-name-gamma]");
        ui.wait_visible("#store-add-fields:not([disabled])");
        assert_eq!(ui.input_state("#store-add-form input[name=name]").1, "");
    })
    .await;
    assert!(!summary(&server, "gamma").await.is_default);
}
