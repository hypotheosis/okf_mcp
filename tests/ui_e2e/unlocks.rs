//! Unlock before access in the console (M14 Task 9e): a refused admin
//! unlocks from Browse, reads, and ends the unlock on the Unlocks page,
//! which a catalog's owner reads redacted; an owner switches maintenance
//! off. And, per `tools/agentic/lessons.md`' console rules: a double click
//! sends one write, a drawer opened again while it runs draws its control
//! disabled, a refusal keeps its reason on screen when the read after it
//! fails, and a late table read never draws over a newer one.

use chrono::Utc;
use okf_mcp::labels::DisplayName;
use okf_mcp::store::audit::AuditActor;
use okf_mcp::store::catalogs::NewCatalog;
use okf_mcp::store::keys::{self, Access, Grants, NewKey};
use okf_mcp::store::settings::{self, SettingKey};
use okf_mcp::store::users::{self, AdminChange, NewUser};
use serde_json::json;

use crate::support::server::TestServer;
use crate::support::stores::create_catalog;
use crate::ui_e2e::catalogs::switcher;
use crate::ui_e2e::harness::{drive, Ui};
use crate::ui_e2e::self_service::{console_base, login_server};

const PASSWORD: &str = "a long passphrase 1";
const STAFF_EMAIL: &str = "staff@example.com";

/// A [`login_server`] with `staff`, an admin user who signs in with
/// [`STAFF_EMAIL`] and [`PASSWORD`], and `require_unlock` on.
async fn locked_server() -> TestServer {
    let server = login_server().await;
    server
        .user_with_password("staff", STAFF_EMAIL, PASSWORD)
        .await;
    let pool = &server.db.pool;
    users::set_admin(
        pool,
        "staff",
        AdminChange {
            on: true,
            allow_last: true,
        },
        &AuditActor::cli(),
        Utc::now(),
    )
    .await
    .expect("make staff an admin");
    crate::support::server::applied(&server.app, async {
        settings::set(
            pool,
            SettingKey::RequireUnlock,
            "true",
            &AuditActor::cli(),
            Utc::now(),
        )
        .await
        .expect("require unlocks");
    })
    .await;
    server
}

/// Fills the open Unlock form for `reason`, one hour.
fn fill_unlock(ui: &Ui, reason: &str) {
    ui.select("#unlock-form select[name=category]", "support");
    ui.fill("#unlock-form input[name=reason]", reason);
    ui.fill("#unlock-form input[name=hours]", "1");
}

/// Whether catalog `name` lets the maintenance runner in, as stored.
async fn maintenance_on(server: &TestServer, name: &str) -> bool {
    sqlx::query_scalar("SELECT maintenance FROM catalogs WHERE name = $1")
        .bind(name)
        .fetch_one(&server.db.pool)
        .await
        .expect("read the catalog's maintenance flag")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refused_admin_unlocks_main_reads_it_and_ends_the_unlock() {
    let server = locked_server().await;
    let owner_email = server.owner_with_password(PASSWORD).await;
    drive(console_base(&server), move |ui| {
        ui.sign_in_password(STAFF_EMAIL, PASSWORD);
        ui.open("/browse/main");
        ui.wait_visible("#browse-locked");
        ui.wait_text("#browse-locked", "needs an unlock");
        // The refusal's toast says what it is, not "cannot do this".
        ui.wait_text("#toasts", "needs an unlock");
        ui.click("#browse-unlock");
        fill_unlock(ui, "ticket 12");
        ui.click("#unlock-form button[type=submit]");
        ui.wait_text("#toasts", "Unlocked main");
        ui.wait_text("#catalog-tree", "Overview");
        ui.open("/unlocks");
        ui.wait_text("#unlocks-table", "ticket 12");
        ui.wait_text("#unlocks-table", "staff");
        ui.click("[data-test=unlock-end-main]");
        ui.click("#confirm-ok");
        ui.wait_text("#toasts", "Ended the unlock of Untitled catalog");
        ui.wait_text("#unlocks-table", "ended");
        ui.open("/browse/main");
        ui.wait_visible("#browse-locked");
        // The catalog's owner reads the unlock redacted: by an operator,
        // with no reason, no staff member and nothing to end.
        ui.click("#signout");
        ui.wait_visible("#login");
        ui.sign_in_password(&owner_email, PASSWORD);
        ui.wait_visible("[data-nav=unlocks]");
        ui.open("/unlocks");
        ui.wait_text("#unlocks-table", "an operator");
        ui.wait_text("#unlocks-table", "Support");
        let table = ui.text("#unlocks-table");
        assert!(
            !table.contains("ticket 12") && !table.contains("staff"),
            "the owner's table names the reason or the staff member: {table}"
        );
        ui.wait_hidden("[data-test=unlock-end-main]");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_non_admin_users_admin_key_is_not_offered_unlock() {
    // Issue #447: only operator staff make unlocks. `helper` is not an
    // admin user and not in `main`'s owner team, so its every-catalog admin
    // key is refused `main` (an unlock is required) and offered no Unlock,
    // in Browse or on the Unlocks page.
    let server = locked_server().await;
    let pool = &server.db.pool;
    let helper = NewUser {
        name: "helper",
        display_name: &okf_mcp::labels::DisplayName::default(),
    };
    users::create(pool, &helper, &AuditActor::cli(), Utc::now())
        .await
        .expect("create helper");
    let new = NewKey {
        name: "helper-root",
        access: Access::Admin,
        maintenance_report: false,
        grants: Grants::All,
        default_catalog: Some("main"),
        actor: "helper-root",
        user: "helper",
        self_issued: false,
        expires_at: None,
        levels: &[],
    };
    let key = keys::create(pool, &new, &AuditActor::cli(), Utc::now())
        .await
        .expect("create helper's admin key");
    drive(console_base(&server), move |ui| {
        ui.login(&key);
        ui.open("/browse/main");
        ui.wait_visible("#browse-locked");
        ui.wait_text("#browse-locked", "needs an unlock");
        // The notice and its button are drawn together.
        ui.wait_hidden("#browse-unlock");
        ui.open("/unlocks");
        ui.wait_visible("#unlocks-refresh");
        ui.wait_hidden("#unlocks-new");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_owner_switches_maintenance_off_for_its_catalog() {
    let server = login_server().await;
    // OWNER's personal team owns main; give OWNER a password to sign in with.
    let owner_email = server.owner_with_password(PASSWORD).await;
    let ran = drive(console_base(&server), move |ui| {
        ui.sign_in_password(&owner_email, PASSWORD);
        ui.wait_visible("[data-need=account] [data-nav=catalogs]");
        ui.open("/catalogs");
        ui.click("[data-catalog=main]");
        ui.wait_visible("#catalog-maintenance:checked");
        ui.wait_text("#catalog-maintenance-state", "on");
        ui.click("#catalog-maintenance");
        ui.wait_text("#toasts", "Maintenance is off for Untitled catalog");
        ui.wait_visible("#catalog-maintenance:not(:checked)");
        ui.wait_text("#catalog-maintenance-state", "off");
    })
    .await;
    if !ran {
        return;
    }
    assert!(
        !maintenance_on(&server, "main").await,
        "the switch did not turn maintenance off"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_maintenance_switch_sends_one_write_and_keeps_a_refusal() {
    let server = login_server().await;
    let owner_email = server.owner_with_password(PASSWORD).await;
    let ran = drive(console_base(&server), move |ui| {
        ui.sign_in_password(&owner_email, PASSWORD);
        ui.open("/catalogs");
        ui.click("[data-catalog=main]");
        // The drawer's own read has answered (the switch is usable).
        ui.wait_text("#catalog-maintenance-state", "on");
        ui.wait_visible("#catalog-maintenance:checked:not([disabled])");
        // Refused, and the read after it fails too: the reason stays, the
        // switch shows the last value, marked out of date, and is usable.
        ui.fail_next("PUT", "/maintenance", 403, "refused by the test");
        ui.fail_next("GET", "/catalogs", 503, "the server is unavailable");
        ui.click("#catalog-maintenance");
        ui.wait_visible("#catalog-maintenance-error");
        ui.wait_text("#catalog-maintenance-error", "refused by the test");
        ui.wait_text("#catalog-maintenance-state", "may be out of date");
        ui.wait_visible("#catalog-maintenance:checked:not([disabled])");
        // A double click sends one write, and a drawer opened again while
        // it runs draws the switch disabled.
        ui.hold_next("PUT", "/api/v1/catalogs/main/maintenance");
        assert!(
            ui.click_twice("#catalog-maintenance"),
            "the switch stayed enabled while its write ran"
        );
        ui.click("#drawer-close");
        ui.click("[data-catalog=main]");
        // Read, and still disabled: the write runs.
        ui.wait_text("#catalog-maintenance-state", "on");
        ui.wait_visible("#catalog-maintenance[disabled]");
        assert_eq!(ui.held_matches(), 1, "a double click sent two writes");
        ui.release_held();
        ui.wait_text("#toasts", "Maintenance is off for Untitled catalog");
        // The reopened drawer shows the write's answer, its refusal gone.
        ui.wait_visible("#catalog-maintenance:not(:checked):not([disabled])");
        ui.wait_hidden("#catalog-maintenance-error");
        ui.wait_text_gone("#catalog-maintenance-state", "out of date");
    })
    .await;
    if !ran {
        return;
    }
    assert!(!maintenance_on(&server, "main").await);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_drawer_opened_after_the_switch_settles_shows_the_saved_value() {
    let server = login_server().await;
    let owner_email = server.owner_with_password(PASSWORD).await;
    let ran = drive(console_base(&server), move |ui| {
        ui.sign_in_password(&owner_email, PASSWORD);
        ui.open("/catalogs");
        ui.click("[data-catalog=main]");
        ui.wait_text("#catalog-maintenance-state", "on");
        ui.click("#catalog-maintenance");
        ui.wait_text("#toasts", "Maintenance is off for Untitled catalog");
        // The write and the read after it have settled.
        ui.wait_text("#catalog-maintenance-state", "off");
        ui.wait_visible("#catalog-maintenance:not(:checked):not([disabled])");
        // Opened again from the same table row (not reloaded): it shows
        // the saved value, not the row's first one.
        ui.mark("#catalog-maintenance");
        ui.click("#drawer-close");
        ui.click("[data-catalog=main]");
        ui.wait_redrawn("#catalog-maintenance");
        ui.wait_text("#catalog-maintenance-state", "off");
        ui.wait_visible("#catalog-maintenance:not(:checked):not([disabled])");
        // So the next click turns it back on, in one request.
        ui.hold_next("PUT", "/api/v1/catalogs/main/maintenance");
        ui.click("#catalog-maintenance");
        assert_eq!(ui.held_matches(), 1, "one click sent two writes");
        ui.release_held();
        ui.wait_text("#toasts", "Maintenance is on for Untitled catalog");
        ui.wait_visible("#catalog-maintenance:checked:not([disabled])");
    })
    .await;
    if !ran {
        return;
    }
    assert!(
        maintenance_on(&server, "main").await,
        "the click after reopening did not turn maintenance back on"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_unlock_is_sent_once_its_refusals_stay_and_a_late_read_never_draws() {
    let server = locked_server().await;
    drive(console_base(&server), move |ui| {
        ui.sign_in_password(STAFF_EMAIL, PASSWORD);
        // The unlock switches are chosen from true and false on Settings.
        ui.open("/settings");
        ui.wait_visible("select[data-test=setting-input-require_unlock]");
        ui.wait_visible("select[data-test=setting-input-unlock_notify_owners]");
        ui.open("/unlocks");
        ui.wait_text("#unlocks-table", "No unlocks");
        // A refused unlock keeps its reason in the form.
        ui.click("#unlocks-new");
        ui.select("#unlock-form select[name=catalog]", "main");
        fill_unlock(ui, "ticket 7");
        ui.fail_next("POST", "/unlocks", 422, "over the hour limit");
        ui.click("#unlock-form button[type=submit]");
        ui.wait_visible("#unlock-form-error");
        ui.wait_text("#unlock-form-error", "over the hour limit");
        ui.wait_visible("#unlock-form button[type=submit]:not([disabled])");
        // A double click sends one unlock; the form opened again for the
        // same catalog meanwhile draws Unlock disabled.
        ui.hold_next("POST", "/api/v1/unlocks");
        assert!(
            ui.click_twice("#unlock-form button[type=submit]"),
            "Unlock stayed enabled while its write ran"
        );
        ui.mark("#unlock-form");
        ui.click("#drawer-close");
        ui.click("#unlocks-new");
        ui.wait_redrawn("#unlock-form");
        ui.select("#unlock-form select[name=catalog]", "main");
        ui.wait_visible("#unlock-form button[type=submit][disabled]");
        assert_eq!(ui.held_matches(), 1, "a double click sent two unlocks");
        ui.release_held();
        ui.wait_text("#toasts", "Unlocked main");
        ui.wait_text("#unlocks-table", "ticket 7");
        ui.wait_text("#unlocks-table", "live");
        // A refused End keeps its reason beside the row when the reload
        // after it fails, and End stays usable.
        ui.fail_next("DELETE", "", 409, "refused by the test");
        ui.fail_next("GET", "/unlocks", 503, "the server is unavailable");
        ui.click("[data-test=unlock-end-main]");
        ui.click("#confirm-ok");
        ui.wait_visible("[data-test^=unlock-error-]");
        ui.wait_text("[data-test^=unlock-error-]", "refused by the test");
        ui.wait_visible("#unlocks-stale");
        ui.wait_visible("[data-test=unlock-end-main]:not([disabled])");
        // An End whose reload fails still draws its answer, marked out of
        // date; and a Refresh that started before it and answers late
        // draws nothing.
        ui.hold_answer("GET", "/unlocks", || ui.click("#unlocks-refresh"));
        ui.fail_next("GET", "/unlocks", 503, "the server is unavailable");
        ui.click("[data-test=unlock-end-main]");
        ui.click("#confirm-ok");
        ui.wait_text("#toasts", "Ended the unlock of Untitled catalog");
        ui.wait_text("#unlocks-table", "ended");
        ui.wait_hidden("[data-test^=unlock-error-]");
        ui.release_held();
        let table = ui.text("#unlocks-table");
        assert!(
            table.contains("ended") && !table.contains("live"),
            "a late read drew over the newer one: {table}"
        );
        ui.wait_visible("#unlocks-stale");
        ui.click("#unlocks-refresh");
        ui.wait_hidden("#unlocks-stale");
        ui.wait_text("#unlocks-table", "ended");
    })
    .await;
}

/// Issue #749: an admin's shell holds only its own user's label, so the
/// Unlocks table reads the label of each staff member its rows name: an
/// admin reads another's unlock by that person's label.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_admin_reads_another_staff_members_unlock_by_label() {
    const CHIEF_EMAIL: &str = "chief@example.com";
    let server = locked_server().await;
    let pool = &server.db.pool;
    server
        .user_with_password("chief", CHIEF_EMAIL, PASSWORD)
        .await;
    users::set_admin(
        pool,
        "chief",
        AdminChange {
            on: true,
            allow_last: true,
        },
        &AuditActor::cli(),
        Utc::now(),
    )
    .await
    .expect("make chief an admin");
    users::set_display_name(
        pool,
        "staff",
        &okf_mcp::labels::DisplayName::parse("Staff Member").expect("a display name"),
        &AuditActor::cli(),
        Utc::now(),
    )
    .await
    .expect("name staff");
    drive(console_base(&server), move |ui| {
        ui.sign_in_password(STAFF_EMAIL, PASSWORD);
        ui.open("/browse/main");
        ui.wait_visible("#browse-locked");
        ui.click("#browse-unlock");
        fill_unlock(ui, "ticket 7");
        ui.click("#unlock-form button[type=submit]");
        ui.wait_text("#toasts", "Unlocked main");
        ui.click("#signout");
        ui.wait_visible("#login");
        ui.sign_in_password(CHIEF_EMAIL, PASSWORD);
        ui.open("/unlocks");
        ui.wait_text("#unlocks-table", "ticket 7");
        ui.wait_text("#unlocks-table", "Staff Member");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_switcher_offers_a_catalog_only_while_it_is_unlocked_and_unlock_still_finds_it() {
    // Issue #955: an admin reaches `main` and `other` but may read neither
    // until an unlock. The shell's switcher lists what may be read; the
    // Catalogs page and the Unlock form still list everything, to unlock it.
    let server = locked_server().await;
    drive(console_base(&server), move |ui| {
        ui.sign_in_password(STAFF_EMAIL, PASSWORD);
        assert!(switcher(ui).is_empty(), "locked catalogs are offered");
        ui.open("/catalogs");
        ui.wait_visible("[data-catalog=main]");
        ui.wait_visible("[data-catalog=other]");
        ui.open("/unlocks");
        ui.click("#unlocks-new");
        // The form's picker finds the locked catalog.
        ui.select("#unlock-form select[name=catalog]", "main");
        fill_unlock(ui, "ticket 955");
        ui.click("#unlock-form button[type=submit]");
        ui.wait_text("#toasts", "Unlocked main");
        // The identity is read again: the switcher offers `main` only.
        ui.poll_eval(
            "() => JSON.stringify([...document.querySelectorAll('#catalog-select option')] \
             .map(option => option.value)) === '[\"main\"]'",
        );
        ui.wait_text("#unlocks-table", "ticket 955");
        ui.click("[data-test=unlock-end-main]");
        ui.click("#confirm-ok");
        ui.wait_text("#toasts", "Ended the unlock of");
        // Ending it takes the catalog out of the switcher again.
        ui.poll_eval("() => document.querySelectorAll('#catalog-select option').length === 0");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_readers_picker_lists_only_the_catalogs_an_admin_may_read() {
    let server = locked_server().await;
    drive(console_base(&server), move |ui| {
        ui.sign_in_password(STAFF_EMAIL, PASSWORD);
        // Nothing is unlocked: the reader has no catalog to offer.
        ui.open_reader("/c");
        ui.wait_visible("#no-catalogs");
        assert!(!ui.present("#catalog-list"), "a locked catalog is listed");
        ui.open("/unlocks");
        ui.click("#unlocks-new");
        ui.select("#unlock-form select[name=catalog]", "main");
        fill_unlock(ui, "ticket 956");
        ui.click("#unlock-form button[type=submit]");
        ui.wait_text("#toasts", "Unlocked main");
        // `main` is the only readable catalog, so the picker takes it and
        // goes home; with `other` listed it would draw a choice instead.
        ui.open_reader("/c");
        ui.wait_visible("#screen-home");
        assert!(!ui.present("#no-catalogs"));
    })
    .await;
}

/// A [`locked_server`] where `staff`'s own team owns `alpha` and `bravo`,
/// so `staff` may read both without an unlock, while `main` and `other`
/// (the fixture owner's) stay locked to it.
async fn staff_with_two_readable_catalogs() -> TestServer {
    let server = locked_server().await;
    crate::support::server::applied(&server.app, async {
        for name in ["alpha", "bravo"] {
            let new = NewCatalog {
                name,
                display_name: &DisplayName::default(),
                description: "",
                owner_team: "staff",
            };
            create_catalog(&server.db.pool, &new, &AuditActor::cli(), Utc::now())
                .await
                .expect("create a catalog of staff's team");
        }
    })
    .await;
    server
}

/// `staff`'s every-catalog admin key, whose default catalog is `default`.
async fn staff_key(server: &TestServer, default: &str) -> String {
    let new = NewKey {
        name: "staff-root",
        access: Access::Admin,
        maintenance_report: false,
        grants: Grants::All,
        default_catalog: Some(default),
        actor: "staff-root",
        user: "staff",
        self_issued: false,
        expires_at: None,
        levels: &[],
    };
    crate::support::server::applied(&server.app, async {
        keys::create(&server.db.pool, &new, &AuditActor::cli(), Utc::now())
            .await
            .expect("create staff's admin key")
    })
    .await
}

/// Selects `before`, then unlocks and selects `main`, ends the unlock on
/// the Unlocks page, and checks the console moved to `expected`: the
/// switcher holds it, and Browse (which opens the selected catalog) reads it
/// with no lock notice.
///
/// # Arguments
/// * `ui` - a page signed in as `staff`, on a page with the shell.
/// * `before` - the readable catalog selected before `main`. Each journey
///   passes one other than `expected`, so a console that put back the
///   previous selection would fail.
/// * `expected` - the catalog the selection must move to.
fn unlock_select_and_end(ui: &Ui, before: &str, expected: &str) {
    assert_ne!(
        before, expected,
        "the journey must not expect the catalog it selected before `main`"
    );
    ui.open("/unlocks");
    ui.select("#catalog-select", before);
    ui.poll_eval(&format!(
        "() => document.querySelector('#catalog-select').value === '{before}'"
    ));
    ui.click("#unlocks-new");
    ui.select("#unlock-form select[name=catalog]", "main");
    fill_unlock(ui, "ticket 1052");
    ui.click("#unlock-form button[type=submit]");
    ui.wait_text("#toasts", "Unlocked main");
    ui.wait_text("#unlocks-table", "ticket 1052");
    // The identity is read again: the switcher now offers `main` too.
    ui.poll_eval(
        "() => [...document.querySelectorAll('#catalog-select option')] \
         .some(option => option.value === 'main')",
    );
    ui.select("#catalog-select", "main");
    ui.poll_eval("() => document.querySelector('#catalog-select').value === 'main'");
    ui.click("[data-test=unlock-end-main]");
    ui.click("#confirm-ok");
    ui.wait_text("#toasts", "Ended the unlock of");
    // `main` leaves the switcher, and the selection moves to a catalog
    // staff may read.
    ui.poll_eval(
        "() => [...document.querySelectorAll('#catalog-select option')] \
         .every(option => option.value !== 'main')",
    );
    ui.poll_eval(&format!(
        "() => document.querySelector('#catalog-select').value === '{expected}'"
    ));
    assert_eq!(switcher(ui), ["alpha", "bravo"]);
    // Toasts are short-lived, and a lock notice could be drawn and then
    // replaced, so a one-shot check could miss either. From here on, before
    // Browse loads, record every toast added and whether `#browse-locked`
    // was ever inserted, and look at the record once the tree is drawn. A
    // watch left by an earlier call on this page is disconnected first, so
    // calling this twice never records an entry twice.
    ui.eval(
        "() => { window.__browseWatch?.observer.disconnect(); \
         const watch = { toasts: [], locked: false }; \
         watch.observer = new MutationObserver(records => { \
             for (const record of records) { \
                 for (const node of record.addedNodes) { \
                     if (node.nodeType !== Node.ELEMENT_NODE) continue; \
                     if (node.closest('#toasts')) watch.toasts.push(node.textContent); \
                     if (node.matches('#browse-locked') || node.querySelector('#browse-locked')) \
                         watch.locked = true; \
                 } \
             } \
         }); \
         watch.observer.observe(document.body, { childList: true, subtree: true }); \
         window.__browseWatch = watch; \
         return true; }",
        json!(null),
    );
    // The page reads the replacement: no lock notice, and Browse shows
    // `expected`, not merely some tree. `alpha` and `bravo` hold the same
    // seeded files, so the catalog's slug under the page title and its
    // links in the tree are what tell them apart.
    ui.open("/browse");
    ui.poll_eval(&format!(
        "() => !document.querySelector('#browse-locked') \
         && document.querySelector('.browse-view .page-head .mono')?.textContent === '{expected}' \
         && (links => links.length > 0 \
             && links.every(link => link.getAttribute('href').startsWith('#/browse/{expected}/')))( \
             [...document.querySelectorAll('#catalog-tree a.tree-link')])"
    ));
    let watch = ui.eval(
        "() => ({ toasts: window.__browseWatch.toasts, locked: window.__browseWatch.locked })",
        json!(null),
    );
    assert_eq!(
        watch.get("locked"),
        Some(&json!(false)),
        "Browse showed the lock notice (`#browse-locked`) before it drew the replacement \
         catalog: {watch}"
    );
    let toasts = &watch["toasts"];
    assert!(
        !toasts.to_string().contains("needs an unlock"),
        "a toast raised while Browse loaded the replacement catalog said it needs an \
         unlock (an UnlockRequired read): {toasts}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ending_an_unlock_moves_a_selected_catalog_to_the_default_when_it_is_readable() {
    // Issue #1052: the branch of `refreshIdentity` that replaces a selected
    // catalog that stopped being readable, default-catalog arm. The default
    // is `bravo`. It is neither the first readable catalog nor the one
    // selected before `main` (`alpha`), so neither of those rules can pick it.
    let server = staff_with_two_readable_catalogs().await;
    let key = staff_key(&server, "bravo").await;
    drive(console_base(&server), move |ui| {
        ui.login(&key);
        ui.wait_text("#whoami", "staff");
        unlock_select_and_end(ui, "alpha", "bravo");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ending_an_unlock_moves_a_selected_catalog_to_the_first_readable_when_the_default_is_locked(
) {
    // Issue #1052, first-readable arm: the default (`main`) is the unlocked
    // catalog that just ended, so the selection falls to `alpha`, the first
    // readable. The catalog selected before `main` is `bravo`, so putting
    // back the previous selection would not pick `alpha`.
    let server = staff_with_two_readable_catalogs().await;
    let key = staff_key(&server, "main").await;
    drive(console_base(&server), move |ui| {
        ui.login(&key);
        ui.wait_text("#whoami", "staff");
        unlock_select_and_end(ui, "bravo", "alpha");
    })
    .await;
}
