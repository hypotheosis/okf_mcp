//! The Stores page (issue #1031): the list with each store's location,
//! credential reference and counts, Add store (a success, and a connection
//! check the server refuses), Set default, Pin and Unpin; what an admin that
//! does not reach every catalog sees. No credential value reaches the page.
//! The `separate_stores` gate (#1232): the page says whether adding a store is
//! on, and the Add form is disabled while it is off.

use chrono::Utc;
use okf_mcp::config::Config;
use okf_mcp::labels::DisplayName;
use okf_mcp::store::audit::AuditActor;
use okf_mcp::store::keys::Access;
use okf_mcp::store::settings::{self, SettingKey};
use okf_mcp::store::stores::{self as store_rows, CredentialKind, StoreLocation, StoreRow};
use okf_mcp::store::teams::{self, NewTeam};
use okf_mcp::stores::StoreName;
use serde_json::json;

use crate::support::pg::STORE_PASSWORD_VAR;
use crate::support::server::{files, TestServer, OWNER};
use crate::ui_e2e::harness::{drive, Ui};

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

/// Turns the `separate_stores` setting on, as `okf-mcp settings set` does.
///
/// # Panics
/// If the setting cannot be written.
async fn enable_separate_stores(server: &TestServer) {
    settings::set(
        &server.db.pool,
        SettingKey::SeparateStores,
        "on",
        &AuditActor::cli(),
        Utc::now(),
    )
    .await
    .expect("turn separate_stores on");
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

/// What no state of the page may hold, whatever the admin typed: a
/// connection string that would carry the credential.
const CONNECTION_STRINGS: [&str; 2] = ["postgres://", "postgresql://"];

/// Asserts that `state` of the Stores page holds no credential: the store
/// password and a connection string are in none of the page's text, any
/// attribute, any field's value, or any toast raised since the watch began.
///
/// Call it after [`Ui::watch_page_load`], so a toast that has already faded
/// is still checked. What each state may legitimately hold (all of it the
/// admin's own input or the server's reference, never the password):
/// - the list: each store's credential reference (kind and variable name),
///   with the Add form empty;
/// - an add being refused: the fields hold what the admin typed (name,
///   host, port, database and the reference's variable name), because the
///   form keeps them for a correction; the refusal names none of them;
/// - an add that succeeded: the form is empty and the toast names the store;
/// - a lesser admin's list: the same as the list, every control disabled.
///
/// # Arguments
/// * `ui` - the page, with a page-load watch running.
/// * `password` - the store password the harness set.
/// * `state` - the state's name, for the failure message.
///
/// # Panics
/// When the password or a connection string is found, naming `state`.
fn assert_no_credential(ui: &Ui, password: &str, state: &str) {
    let page = ui.eval(EVERYTHING_SHOWN, json!(null));
    let page = page.as_str().expect("the page's text");
    let toasts = ui.page_load_record().toasts.join(" ");
    for (place, shown) in [("the page", page), ("a toast", toasts.as_str())] {
        assert!(
            !shown.contains(password),
            "{state}: {place} shows the store password"
        );
        for shape in CONNECTION_STRINGS {
            assert!(
                !shown.contains(shape),
                "{state}: {place} shows a connection string ({shape})"
            );
        }
    }
}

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
    drive(server.base.clone(), move |ui| {
        ui.login(&admin);
        ui.watch_page_load(&[]);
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
        assert_no_credential(ui, &password, "the list");
        assert!(ui.text("body").contains("Never type the password here"));
        ui.assert_no_console_errors();
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_admin_adds_a_store_and_a_refused_check_echoes_nothing() {
    let server = server().await;
    enable_separate_stores(&server).await;
    let database = server.db.extra_store_database("beta").await;
    let (host, port) = server_address(&server);
    let password = store_password();
    let admin = server.key("console-admin", Access::Admin, &[], None).await;
    drive(server.base.clone(), move |ui| {
        ui.login(&admin);
        ui.open("/stores");
        ui.wait_visible("[data-test=store-name-main]");
        // Every toast from here on is recorded, so a refusal's toast that
        // fades before a read is still scanned.
        ui.watch_page_load(&[]);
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
        assert_no_credential(
            ui,
            &password,
            "a refused add (the reference's variable unset)",
        );
        // The same store with the reference that does resolve to the
        // password: the server reads the password and the connection
        // still fails, so the refusal is drawn from a resolved credential.
        ui.fill(
            "#store-add-form input[name=credential_ref]",
            STORE_PASSWORD_VAR,
        );
        ui.mark("#store-add-error");
        ui.click("#store-add-form button[type=submit]");
        ui.wait_redrawn("#store-add-error");
        ui.wait_text("#store-add-error", "cannot be reached");
        assert!(!ui.present("[data-test=store-name-lost]"));
        assert_no_credential(ui, &password, "a refused add (the password resolved)");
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
        assert_no_credential(ui, &password, "a successful add");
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
    let password = store_password();
    drive(server.base.clone(), move |ui| {
        ui.login(&admin);
        ui.open("/stores");
        ui.wait_visible("[data-test=store-flag-main]");
        ui.watch_page_load(&[]);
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
        // The held write's page (pending, controls disabled) is replaced
        // when the answer redraws it, so it is scanned before the release.
        assert_no_credential(ui, &password, "a Set default held in flight");
        ui.release_held();
        ui.wait_visible("[data-test=store-flag-acme]");
        ui.wait_hidden("[data-test=store-flag-main]");
        ui.wait_visible("[data-test=store-set-default-acme][disabled]");
        ui.wait_text("#toasts", "New catalogs now go on acme");
        assert_no_credential(ui, &password, "after Set default");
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
    let password = store_password();
    drive(server.base.clone(), move |ui| {
        ui.login(&admin);
        ui.open("/stores");
        ui.wait_text("[data-test=store-pinned-acme]", "No team pinned");
        ui.watch_page_load(&[]);
        ui.wait_visible("[data-test=store-pin-acme][disabled]");
        ui.select("[data-test=store-pin-select-acme]", "family");
        ui.wait_visible("[data-test=store-pin-acme]:not([disabled])");
        ui.click("[data-test=store-pin-acme]");
        ui.wait_text("[data-test=store-teams-acme]", "1 team");
        ui.wait_visible("[data-test=store-unpin-acme-family]");
        ui.wait_text("#toasts", "to acme");
        // The pinned row is replaced by the unpinned one, so it is scanned
        // before Unpin: its text, attributes and fields, and the Pin toast.
        assert_no_credential(ui, &password, "after Pin (the pinned row)");
        ui.click("[data-test=store-unpin-acme-family]");
        ui.wait_text("[data-test=store-pinned-acme]", "No team pinned");
        ui.wait_text("[data-test=store-teams-acme]", "0 teams");
        assert_no_credential(ui, &password, "after Unpin (the unpinned row)");
    })
    .await;
    assert!(summary(&server, "acme").await.pinned_team_names.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pin_the_server_refuses_keeps_its_reason_beside_the_table() {
    let server = server().await;
    register(&server, "acme").await;
    let admin = server.key("console-admin", Access::Admin, &[], None).await;
    let password = store_password();
    drive(server.base.clone(), move |ui| {
        ui.login(&admin);
        ui.open("/stores");
        ui.wait_visible("[data-test=store-name-acme]");
        ui.watch_page_load(&[]);
        // The server refuses the pin (a team deleted elsewhere since the
        // page drew it): its reason stays beside the table, and the next
        // read still draws the controls.
        ui.select("[data-test=store-pin-select-acme]", "family");
        ui.fail_next("PUT", "/api/v1/teams/family/store", 404, "no such team");
        ui.click("[data-test=store-pin-acme]");
        ui.wait_text("#stores-error", "no such team");
        ui.wait_visible("[data-test=store-pin-acme]");
        assert_no_credential(ui, &password, "a refused pin");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_admin_who_does_not_reach_every_catalog_sees_the_list_without_controls() {
    let server = server().await;
    register(&server, "acme").await;
    let password = store_password();
    let scoped = server
        .key("console-scoped", Access::Admin, &["main"], Some("main"))
        .await;
    drive(server.base.clone(), move |ui| {
        ui.login(&scoped);
        ui.open("/stores");
        ui.watch_page_load(&[]);
        ui.wait_text("#stores-readonly", "every catalog");
        ui.wait_visible("[data-test=store-name-acme]");
        ui.wait_text("[data-test=store-flag-main]", "default");
        ui.wait_visible("[data-test=store-set-default-acme][disabled]");
        ui.wait_visible("[data-test=store-pin-acme][disabled]");
        ui.wait_visible("[data-test=store-pin-select-acme][disabled]");
        ui.wait_visible("#store-add-form button[type=submit][disabled]");
        ui.wait_visible("#store-add-form input[name=name][disabled]");
        assert_no_credential(ui, &password, "a lesser admin's list");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_add_form_cannot_change_while_its_request_is_held() {
    let server = server().await;
    enable_separate_stores(&server).await;
    let database = server.db.extra_store_database("gamma").await;
    let (host, port) = server_address(&server);
    let admin = server.key("console-admin", Access::Admin, &[], None).await;
    let password = store_password();
    drive(server.base.clone(), move |ui| {
        ui.login(&admin);
        ui.open("/stores");
        ui.wait_visible("[data-test=store-name-main]");
        ui.watch_page_load(&[]);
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
        assert_no_credential(ui, &password, "an add held in flight");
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
        assert_no_credential(ui, &password, "after a held add completes");
    })
    .await;
    assert!(!summary(&server, "gamma").await.is_default);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn with_separate_stores_off_the_page_says_so_and_the_add_form_is_disabled() {
    let server = server().await;
    register(&server, "acme").await;
    let admin = server.key("console-admin", Access::Admin, &[], None).await;
    let password = store_password();
    drive(server.base.clone(), move |ui| {
        ui.login(&admin);
        ui.watch_page_load(&[]);
        ui.open("/stores");
        ui.wait_visible("[data-test=store-name-acme]");
        // The state and where to change it; what keeps working.
        ui.wait_text("#store-gate-note", "Separate stores are off");
        ui.wait_text("#store-gate-note", "separate_stores setting in Settings");
        ui.wait_text("#store-gate-note", "keep working");
        ui.wait_visible("#store-add-fields[disabled]");
        ui.wait_visible("#store-add-form button[type=submit]:disabled");
        // Stores already added are not cut off: their controls are live.
        ui.wait_visible("[data-test=store-set-default-acme]:not([disabled])");
        ui.select("[data-test=store-pin-select-acme]", "family");
        ui.wait_visible("[data-test=store-pin-acme]:not([disabled])");
        assert_no_credential(ui, &password, "the list with separate stores off");
        ui.assert_no_console_errors();
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn with_separate_stores_on_the_page_says_so_and_the_add_form_is_enabled() {
    let server = server().await;
    // Registering a store also gives the harness its password to scan for.
    register(&server, "acme").await;
    enable_separate_stores(&server).await;
    let admin = server.key("console-admin", Access::Admin, &[], None).await;
    let password = store_password();
    drive(server.base.clone(), move |ui| {
        ui.login(&admin);
        ui.watch_page_load(&[]);
        ui.open("/stores");
        ui.wait_visible("[data-test=store-name-acme]");
        ui.wait_text("#store-gate-note", "Separate stores are enabled");
        ui.wait_visible("#store-add-fields:not([disabled])");
        ui.wait_visible("#store-add-form button[type=submit]:not([disabled])");
        assert_no_credential(ui, &password, "the list with separate stores on");
    })
    .await;
}
