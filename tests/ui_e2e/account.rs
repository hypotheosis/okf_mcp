//! The Account page (M12 Task 14b): changing the password (and signing in
//! with the new one), a wrong current password refused without signing
//! out, passkeys (an add through the browser's authenticator, rename,
//! remove, an add the browser prompt cancels, and the last sign-in method
//! kept), signing sessions out one at a time (another browser's, and this
//! one's), unlinking an identity, the ceiling as `/me` gives it now and
//! recent sign-ins, linking an identity through a mock OIDC provider (and a
//! link the server refuses), a credential that fails verification at
//! finish, and what a key sees. M17 Task 10a adds the display name (edit,
//! refusal, the Account ID line) and the "Teams you own" editor.

use std::time::Duration;

use chrono::Utc;
use okf_mcp::config::AuthConfig;
use okf_mcp::labels::DisplayName;
use okf_mcp::store::keys::Access;
use okf_mcp::store::passwords::{self, SignInOutcome};
use okf_mcp::store::{ceiling, identities, passkeys, teams, user_sessions, users};
use serde_json::json;
use webauthn_authenticator_rs::prelude::WebauthnAuthenticator as _;
use webauthn_authenticator_rs::softpasskey::SoftPasskey;
use webauthn_rs::prelude::{Passkey, Url, Uuid, WebauthnBuilder};

use rustwright::GotoOptions;

use crate::support::server::TestServer;
use crate::ui_e2e::harness::{drive, Ui};
use crate::ui_e2e::oidc_mock::{self as idp, MockIdp};
use crate::ui_e2e::self_service::{
    console_base, login_server, login_server_with, member, EMAIL, PASSWORD,
};
use okf_mcp::store::audit::AuditActor;
use okf_mcp::store::ceiling::NewEntitlement;

/// The password the first journey changes to.
const NEW_PASSWORD: &str = "a different long passphrase";

/// The status of `GET /api/v1/session` with the page's cookie.
const SESSION_STATUS: &str = "async () => (await fetch('/api/v1/session')).status";

/// alice's user id, for the store calls that take one.
async fn alices_id(pool: &sqlx::PgPool) -> String {
    users::find_by_email(pool, EMAIL)
        .await
        .expect("find alice")
        .expect("alice exists")
        .id
}

/// A passkey for `user_id`, registered with `webauthn-rs`'s software
/// authenticator as the setup page would. Its relying party is
/// `localhost`; the Account page never checks a stored passkey's origin,
/// it only lists, renames and removes it.
fn soft_passkey(user_id: &str) -> Passkey {
    let origin = Url::parse("http://localhost").expect("origin");
    let webauthn = WebauthnBuilder::new("localhost", &origin)
        .expect("relying party")
        .rp_name("okf")
        .build()
        .expect("webauthn");
    let handle = Uuid::parse_str(user_id).expect("user ids are UUIDs");
    let (challenge, state) = webauthn
        .start_passkey_registration(handle, EMAIL, "alice", None)
        .expect("start registration");
    // `true`: report user verification, which passkeys require.
    let mut authenticator = SoftPasskey::new(true);
    let credential = authenticator
        .do_registration(origin, challenge)
        .expect("the authenticator registers");
    webauthn
        .finish_passkey_registration(&credential, &state)
        .expect("finish registration")
}

/// Stores a [`soft_passkey`] of alice's called `name`.
async fn alices_passkey(pool: &sqlx::PgPool, id: &str, name: &str) {
    passkeys::add(pool, id, &soft_passkey(id), name, Utc::now())
        .await
        .expect("store the passkey");
}

/// Starts another console session of alice's, in a browser called
/// `agent`, as signing in elsewhere would.
async fn another_session(pool: &sqlx::PgPool, id: &str, agent: &str) {
    user_sessions::create(
        pool,
        id,
        None,
        agent,
        Duration::from_secs(7 * 86_400),
        Utc::now(),
    )
    .await
    .expect("another session");
}

/// The environment variable that holds the mock provider's client secret.
/// Every journey sets it to the same value, so they can share it.
const OIDC_SECRET_ENV: &str = "OKF_UI_E2E_ACCOUNT_OIDC_SECRET";

/// A [`login_server`] whose one OIDC provider, `example`, is `idp`.
///
/// # Arguments
/// * `idp` - a running mock provider.
///
/// # Returns
/// The running server.
async fn oidc_server(idp_server: &MockIdp) -> TestServer {
    // Edition 2021: `set_var` is a safe call. Every writer sets one value.
    std::env::set_var(OIDC_SECRET_ENV, idp::SECRET);
    login_server_with(AuthConfig {
        oidc: vec![idp::provider(idp_server, OIDC_SECRET_ENV)],
        ..AuthConfig::default()
    })
    .await
}

/// Waits until the Account page has drawn every section (its view carries
/// `data-loaded=true`, set once all six reads have settled).
///
/// # Arguments
/// * `ui` - the browser the journey drives.
///
/// # Panics
/// When the page is not fully drawn within the harness's wait.
fn wait_loaded(ui: &Ui) {
    ui.wait_visible("#main .view[data-loaded=true]");
}

/// Opens the Account page and waits until it has drawn every section.
///
/// The six sections load in any order and each one moves the controls below
/// it, so a control that is visible is not yet in its final place: a click
/// on it can land on an element a later section redraws (`Detached`), or
/// miss a section that has not answered within the wait on a loaded machine
/// (issues #373, #440, #500). A journey that must see the page before it is
/// loaded (a held read), or on which it never loads (a key's session is
/// refused the page), opens it with `ui.open` instead.
///
/// # Arguments
/// * `ui` - the browser the journey drives.
///
/// # Panics
/// When the page is not fully drawn within the harness's wait.
fn open_account(ui: &Ui) {
    // raw-open: this is the helper itself.
    ui.open("/account");
    wait_loaded(ui);
}

/// The `data-test` of the Sign out button on the session row whose text
/// contains `agent`, in `#session-table`.
fn revoke_button_of(ui: &Ui, agent: &str) -> String {
    let test = ui.eval(
        "(agent) => [...document.querySelectorAll('#session-table tbody tr')] \
         .find(row => row.textContent.includes(agent)) \
         ?.querySelector('button')?.dataset.test ?? null",
        json!(agent),
    );
    test.as_str()
        .unwrap_or_else(|| panic!("no session row for {agent:?}"))
        .to_string()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_member_changes_their_password_and_signs_in_with_the_new_one() {
    let server = login_server().await;
    member(&server, Access::Write).await;
    let ran = drive(console_base(&server), |ui| {
        ui.sign_in_password(EMAIL, PASSWORD);
        open_account(ui);
        ui.wait_visible("#password-form");
        ui.fill("#password-form input[name=current]", PASSWORD);
        ui.fill("#password-form input[name=password]", NEW_PASSWORD);
        ui.fill("#password-form input[name=confirm]", NEW_PASSWORD);
        ui.click("#password-form button[type=submit]");
        ui.wait_text("#toasts", "Password changed");
        ui.click("#signout");
        ui.wait_visible("#signin-form");
        ui.sign_in_password(EMAIL, NEW_PASSWORD);
        ui.wait_text("#whoami", "alice");
    })
    .await;
    if !ran {
        return;
    }
    let pool = &server.db.pool;
    let old = passwords::verify(pool, EMAIL, PASSWORD, Utc::now())
        .await
        .expect("verify the old password");
    assert!(matches!(old, SignInOutcome::Failed));
    let new = passwords::verify(pool, EMAIL, NEW_PASSWORD, Utc::now())
        .await
        .expect("verify the new password");
    assert!(matches!(new, SignInOutcome::Ok(_)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_wrong_current_password_is_refused_and_keeps_the_session() {
    let server = login_server().await;
    member(&server, Access::Write).await;
    let ran = drive(console_base(&server), |ui| {
        ui.sign_in_password(EMAIL, PASSWORD);
        open_account(ui);
        ui.fill(
            "#password-form input[name=current]",
            "not the password at all",
        );
        ui.fill("#password-form input[name=password]", NEW_PASSWORD);
        ui.fill("#password-form input[name=confirm]", NEW_PASSWORD);
        ui.click("#password-form button[type=submit]");
        // The 403's own reason, not the generic "cannot do this".
        ui.wait_text("#toasts", "the current password is incorrect");
        assert!(!ui.text("#toasts").contains("cannot do this"));
        // Still signed in, still on the page: a 403 is not a 401.
        assert!(ui.page.is_visible("#password-form").expect("visible"));
        assert!(!ui.page.is_visible("#login").expect("visible"));
        assert_eq!(ui.eval(SESSION_STATUS, json!(null)), json!(200));
        ui.wait_text("#whoami", "alice");
    })
    .await;
    if !ran {
        return;
    }
    let kept = passwords::verify(&server.db.pool, EMAIL, PASSWORD, Utc::now())
        .await
        .expect("verify");
    assert!(
        matches!(kept, SignInOutcome::Ok(_)),
        "the password is unchanged"
    );
}

/// The selector of the show/hide button of the password field `field`.
fn reveal(field: &str) -> String {
    format!("#password-form [data-reveal-for='{field}']")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn each_password_field_has_its_own_show_hide_button_and_the_form_still_works() {
    let server = login_server().await;
    member(&server, Access::Write).await;
    let ran = drive(console_base(&server), |ui| {
        ui.sign_in_password(EMAIL, PASSWORD);
        open_account(ui);
        ui.wait_visible("#password-form");
        let current = "#password-form input[name=current]";
        let next = "#password-form input[name=password]";
        let confirm = "#password-form input[name=confirm]";
        // Every field starts masked, with a named, unpressed button.
        for input in [current, next, confirm] {
            assert_eq!(ui.input_state(input).0, "password", "{input}");
        }
        for (field, label) in [
            ("current password", "Show current password"),
            ("new password", "Show new password"),
            (
                "new password confirmation",
                "Show new password confirmation",
            ),
        ] {
            let button = reveal(field);
            assert_eq!(ui.attribute(&button, "aria-label"), label);
            assert_eq!(ui.attribute(&button, "aria-pressed"), "false");
            assert_eq!(ui.attribute(&button, "type"), "button");
        }
        // The input keeps its visible label as its name.
        assert_eq!(ui.attribute(next, "aria-label"), "New password");

        ui.fill(current, PASSWORD);
        ui.fill(next, NEW_PASSWORD);
        ui.fill(confirm, NEW_PASSWORD);
        // Any toggle that sent the form would make this request.
        ui.hold_next("PUT", "/me/password");

        // One button reveals only its own field, with the value intact.
        ui.click(&reveal("new password"));
        assert_eq!(ui.input_state(next), ("text".into(), NEW_PASSWORD.into()));
        assert_eq!(ui.input_state(confirm).0, "password");
        assert_eq!(ui.input_state(current).0, "password");
        assert_eq!(
            ui.attribute(&reveal("new password"), "aria-label"),
            "Hide new password"
        );
        assert_eq!(
            ui.attribute(&reveal("new password"), "aria-pressed"),
            "true"
        );
        // Both new fields can be shown at once, to compare them.
        ui.click(&reveal("new password confirmation"));
        assert_eq!(ui.input_state(next).1, ui.input_state(confirm).1);
        assert_eq!(ui.input_state(confirm).0, "text");
        // A second click masks only its field again.
        ui.click(&reveal("new password"));
        assert_eq!(ui.input_state(next).0, "password");
        assert_eq!(ui.input_state(confirm).0, "text");
        assert_eq!(ui.held_matches(), 0, "a toggle sent the form");
        // Typing continues in the revealed field.
        ui.fill(confirm, "changed my mind");
        assert_eq!(ui.input_state(confirm).1, "changed my mind");
        ui.click(&reveal("new password confirmation"));
        ui.click(&reveal("current password"));
        assert_eq!(ui.input_state(current).0, "text");
        // Submitting with a field revealed works as with all masked: the
        // confirmation check still sees the two values.
        ui.click("#password-form button[type=submit]");
        ui.wait_text("#toasts", "differ");
        assert_eq!(ui.held_matches(), 0, "mismatched passwords were sent");
        ui.fill(confirm, NEW_PASSWORD);
        ui.click("#password-form button[type=submit]");
        assert_eq!(ui.held_matches(), 1, "the matching passwords are sent once");
        ui.release_held();
        ui.wait_text("#toasts", "Password changed");
        // A redrawn form is masked again.
        ui.wait_visible("#password-form");
        assert_eq!(ui.input_state(next).0, "password");
    })
    .await;
    if !ran {
        return;
    }
    let changed = passwords::verify(&server.db.pool, EMAIL, NEW_PASSWORD, Utc::now())
        .await
        .expect("verify the new password");
    assert!(matches!(changed, SignInOutcome::Ok(_)), "the new one works");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mismatched_new_passwords_are_caught_before_sending() {
    let server = login_server().await;
    member(&server, Access::Write).await;
    let ran = drive(console_base(&server), |ui| {
        ui.sign_in_password(EMAIL, PASSWORD);
        open_account(ui);
        ui.fill("#password-form input[name=current]", PASSWORD);
        ui.fill("#password-form input[name=password]", NEW_PASSWORD);
        ui.fill(
            "#password-form input[name=confirm]",
            "something else entirely",
        );
        ui.click("#password-form button[type=submit]");
        ui.wait_text("#toasts", "differ");
        // Still signed in, still on the page.
        ui.wait_visible("#password-form");
    })
    .await;
    if !ran {
        return;
    }
    let kept = passwords::verify(&server.db.pool, EMAIL, PASSWORD, Utc::now())
        .await
        .expect("verify");
    assert!(matches!(kept, SignInOutcome::Ok(_)), "nothing was sent");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_member_adds_a_passkey_with_the_browser_and_other_sessions_end() {
    let server = login_server().await;
    member(&server, Access::Write).await;
    let pool = &server.db.pool;
    let id = alices_id(pool).await;
    another_session(pool, &id, "phone browser").await;
    let ran = drive(console_base(&server), |ui| {
        ui.sign_in_password(EMAIL, PASSWORD);
        let _authenticator = ui.virtual_authenticator();
        open_account(ui);
        ui.wait_text("#session-table", "phone browser");
        ui.wait_text("#passkey-list", "No passkeys yet");
        ui.fill("#passkey-name", "laptop");
        // "Keep me signed in elsewhere" stays unticked.
        ui.click("#passkey-add");
        ui.wait_text("#toasts", "Added passkey laptop");
        ui.wait_visible("[data-test=passkey-laptop]");
        ui.wait_text_gone("#session-table", "phone browser");
        ui.wait_text("#session-table", "this browser");
    })
    .await;
    if !ran {
        return;
    }
    let stored = passkeys::list(pool, &id).await.expect("list passkeys");
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].name, "laptop");
    let left = user_sessions::list(pool, &id, None)
        .await
        .expect("list sessions");
    assert_eq!(left.len(), 1, "the phone's session ended; this one is kept");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_member_renames_and_removes_a_passkey_and_a_cancelled_add_adds_none() {
    let server = login_server().await;
    member(&server, Access::Write).await;
    let id = alices_id(&server.db.pool).await;
    alices_passkey(&server.db.pool, &id, "laptop").await;
    let ran = drive(console_base(&server), |ui| {
        ui.sign_in_password(EMAIL, PASSWORD);
        open_account(ui);
        ui.wait_visible("[data-test=passkey-laptop]");
        // Rename: a write signed in by session, so it also proves the
        // console sends the CSRF header.
        ui.fill("[data-test=passkey-laptop] input", "work-laptop");
        ui.click("[data-test=passkey-rename-laptop]");
        ui.wait_visible("[data-test=passkey-work-laptop]");
        // A cancelled browser prompt adds nothing, is no error toast and
        // no script error.
        ui.eval(
            "() => { navigator.credentials.create = () => Promise.reject( \
                 new DOMException('The prompt was cancelled.', 'NotAllowedError')); \
             return true; }",
            json!(null),
        );
        ui.fill("#passkey-name", "phone");
        ui.click("#passkey-add");
        ui.wait_text("#toasts .toast-info", "No passkey was added");
        assert!(!ui.page.is_visible("#toasts .toast-error").expect("visible"));
        assert!(!ui
            .page
            .is_visible("[data-test=passkey-phone]")
            .expect("visible"));
        // Remove: alice still has a password, so this is not her last method.
        ui.click("[data-test=passkey-remove-work-laptop]");
        ui.click("#confirm-ok");
        ui.wait_text("#passkey-list", "No passkeys yet");
    })
    .await;
    if !ran {
        return;
    }
    let left = passkeys::list(&server.db.pool, &id).await.expect("list");
    assert!(left.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_last_sign_in_method_stays_and_the_page_says_why() {
    let server = login_server().await;
    member(&server, Access::Write).await;
    let pool = server.db.pool.clone();
    let id = alices_id(&pool).await;
    alices_passkey(&pool, &id, "laptop").await;
    // The journey runs on a blocking thread; this handle lets it change the
    // store on the test's runtime mid-session.
    let runtime = tokio::runtime::Handle::current();
    let (journey_pool, journey_id) = (pool.clone(), id.clone());
    let ran = drive(console_base(&server), move |ui| {
        ui.sign_in_password(EMAIL, PASSWORD);
        // Signed in, alice is left with the passkey alone (as if she had
        // only ever set up a passkey).
        runtime.block_on(async {
            sqlx::query("UPDATE users SET password_hash = NULL WHERE id = $1")
                .bind(&journey_id)
                .execute(&journey_pool)
                .await
                .expect("drop alice's password");
        });
        open_account(ui);
        ui.click("[data-test=passkey-remove-laptop]");
        ui.click("#confirm-ok");
        // The 409's reason.
        ui.wait_text("#toasts", "last way to sign in");
        ui.wait_visible("[data-test=passkey-laptop]");
    })
    .await;
    if !ran {
        return;
    }
    let left = passkeys::list(&pool, &id).await.expect("list");
    assert_eq!(left.len(), 1, "the last sign-in method is kept");
}

/// The same for the passkey list (issue #778): a late older answer, which
/// still lists the passkey, must not redraw over the newer empty list.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_late_older_passkey_list_does_not_redraw_over_a_newer_one() {
    let server = login_server().await;
    member(&server, Access::Write).await;
    let id = alices_id(&server.db.pool).await;
    alices_passkey(&server.db.pool, &id, "laptop").await;
    let ran = drive(console_base(&server), |ui| {
        ui.sign_in_password(EMAIL, PASSWORD);
        open_account(ui);
        ui.wait_visible("[data-test=passkey-laptop]");
        ui.hold_answer("GET", "/api/v1/me/passkeys", || {
            ui.fill("[data-test=passkey-laptop] input", "work-laptop");
            ui.click("[data-test=passkey-rename-laptop]");
        });
        ui.click("[data-test=passkey-remove-laptop]");
        ui.click("#confirm-ok");
        ui.wait_text("#passkey-list", "No passkeys yet");
        // The held answer still lists the renamed passkey.
        ui.release_held();
        assert!(
            !ui.present("[data-test=passkey-work-laptop]"),
            "the older read redrew the passkey list"
        );
    })
    .await;
    if !ran {
        return;
    }
    let left = passkeys::list(&server.db.pool, &id).await.expect("list");
    assert!(left.is_empty());
}

/// The same for the linked-accounts list (issue #778), which also feeds the
/// delete section's re-authentication choices: a late older answer, which
/// still lists the second identity, must not redraw over the newer empty
/// list. The account keeps its password, so both unlinks are allowed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_late_older_identity_list_does_not_redraw_over_a_newer_one() {
    let server = login_server().await;
    member(&server, Access::Write).await;
    let pool = server.db.pool.clone();
    let id = alices_id(&pool).await;
    for (provider, subject) in [("example", "subject-1"), ("second", "subject-2")] {
        identities::link(&pool, &id, provider, subject, EMAIL, Utc::now())
            .await
            .expect("link an identity");
    }
    let ran = drive(console_base(&server), |ui| {
        ui.sign_in_password(EMAIL, PASSWORD);
        open_account(ui);
        ui.wait_visible("[data-test=identity-second]");
        ui.hold_answer("GET", "/api/v1/me/identities", || {
            ui.click("[data-test=identity-unlink-example]");
            ui.click("#confirm-ok");
        });
        ui.click("[data-test=identity-unlink-second]");
        ui.click("#confirm-ok");
        ui.wait_text("#identity-list", "No linked accounts");
        // The held answer still lists the second identity.
        ui.release_held();
        assert!(
            !ui.present("[data-test=identity-second]"),
            "the older read redrew the linked accounts"
        );
        assert!(!ui.present("[data-test=identity-example]"));
    })
    .await;
    if !ran {
        return;
    }
    let left = identities::list(&pool, &id).await.expect("list");
    assert!(left.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_member_signs_out_other_sessions_one_at_a_time() {
    let server = login_server().await;
    member(&server, Access::Write).await;
    let pool = &server.db.pool;
    let id = alices_id(pool).await;
    for agent in ["phone browser", "tablet browser"] {
        another_session(pool, &id, agent).await;
    }
    let ran = drive(console_base(&server), |ui| {
        ui.sign_in_password(EMAIL, PASSWORD);
        open_account(ui);
        ui.wait_text("#session-table", "phone browser");
        ui.wait_text("#session-table", "this browser");
        let phone = revoke_button_of(ui, "phone browser");
        ui.click(&format!("[data-test={phone}]"));
        ui.wait_text_gone("#session-table", "phone browser");
        // Each other session has its own Sign out (Task 10b's
        // DELETE /api/v1/me/sessions/{id_prefix}).
        let tablet = revoke_button_of(ui, "tablet browser");
        ui.click(&format!("[data-test={tablet}]"));
        ui.wait_text_gone("#session-table", "tablet browser");
        // This browser is still signed in, and its session still works.
        ui.wait_text("#session-table", "this browser");
        assert_eq!(ui.eval(SESSION_STATUS, json!(null)), json!(200));
        assert!(!ui.page.is_visible("#login").expect("visible"));
    })
    .await;
    if !ran {
        return;
    }
    let left = user_sessions::list(pool, &id, None).await.expect("list");
    assert_eq!(left.len(), 1, "only the journey's own session is left");
}

/// An older `/me/sessions` answer that arrives last must not redraw the
/// table over the newer one (issue #778): signing the phone out starts a
/// read whose answer is held, signing the tablet out starts a newer read,
/// and the held (older) answer, which still lists the tablet, comes last.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_late_older_session_list_does_not_redraw_over_a_newer_one() {
    let server = login_server().await;
    member(&server, Access::Write).await;
    let pool = &server.db.pool;
    let id = alices_id(pool).await;
    for agent in ["phone browser", "tablet browser"] {
        another_session(pool, &id, agent).await;
    }
    drive(console_base(&server), |ui| {
        ui.sign_in_password(EMAIL, PASSWORD);
        open_account(ui);
        ui.wait_text("#session-table", "tablet browser");
        let phone = revoke_button_of(ui, "phone browser");
        let tablet = revoke_button_of(ui, "tablet browser");
        ui.hold_answer("GET", "/api/v1/me/sessions", || {
            ui.click(&format!("[data-test={phone}]"));
        });
        ui.click(&format!("[data-test={tablet}]"));
        ui.wait_text_gone("#session-table", "tablet browser");
        // The older answer still lists the tablet as live.
        ui.release_held();
        assert!(
            !ui.text("#session-table").contains("tablet browser"),
            "the older read redrew the session table"
        );
        assert!(!ui.text("#session-table").contains("phone browser"));
    })
    .await;
}

/// Several paths redraw the profile from a `/me` read (the first load, a
/// rename, a password change). A password change starts a read whose answer
/// is held (it still carries the old display name), a rename starts a newer
/// one that draws the new name, and the held (older) answer comes last: it
/// must not bring the old name back.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_late_older_account_read_does_not_redraw_over_a_newer_one() {
    let server = login_server().await;
    member(&server, Access::Write).await;
    drive(console_base(&server), |ui| {
        ui.sign_in_password(EMAIL, PASSWORD);
        open_account(ui);
        ui.wait_visible("#account-display-name");
        ui.fill("#password-form input[name=current]", PASSWORD);
        ui.fill("#password-form input[name=password]", NEW_PASSWORD);
        ui.fill("#password-form input[name=confirm]", NEW_PASSWORD);
        ui.hold_answer("GET", "/api/v1/me", || {
            ui.click("#password-form button[type=submit]");
        });
        // The newer read: a rename, answered at once.
        // Mark the form drawn so far: the rename's read has drawn once a
        // form without the mark is there.
        ui.eval(
            "() => document.querySelector('#account-display-name').dataset.old = '1'",
            json!(null),
        );
        ui.fill("#account-display-name", "Alice B");
        ui.click("#account-display-name-save");
        ui.wait_text("#toasts", "Display name saved");
        ui.wait_visible("#account-display-name:not([data-old])");
        assert_eq!(ui.eval(DISPLAY_NAME_VALUE, json!(null)), "Alice B");
        // The older answer still carries the name from before the rename.
        ui.release_held();
        assert_eq!(
            ui.eval(DISPLAY_NAME_VALUE, json!(null)),
            "Alice B",
            "the older read redrew the profile"
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn signing_this_browser_out_from_the_account_page_ends_its_session() {
    let server = login_server().await;
    member(&server, Access::Write).await;
    let pool = &server.db.pool;
    let id = alices_id(pool).await;
    another_session(pool, &id, "phone browser").await;
    let ran = drive(console_base(&server), |ui| {
        ui.sign_in_password(EMAIL, PASSWORD);
        open_account(ui);
        ui.wait_text("#session-table", "phone browser");
        let here = revoke_button_of(ui, "this browser");
        ui.click(&format!("[data-test={here}]"));
        ui.click("#confirm-ok");
        // Signed out cleanly: the shared sign-in, coming back to the
        // console's root, and no session.
        ui.wait_visible("#signin-form");
        assert_eq!(ui.eval(SESSION_STATUS, json!(null)), json!(401));
        assert_eq!(
            ui.attribute("#signin-form input[name=return_to]", "value"),
            "/ui/"
        );
        // A reload of the console goes to the same page, not to the card.
        ui.open("");
        ui.wait_visible("#signin-form");
        assert!(!ui.page.is_visible("#login").expect("visible"));
    })
    .await;
    if !ran {
        return;
    }
    let left = user_sessions::list(pool, &id, None).await.expect("list");
    assert_eq!(left.len(), 1, "the phone's session is untouched");
    assert_eq!(left[0].user_agent, "phone browser");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_member_unlinks_an_identity_and_sees_their_ceiling_and_sign_ins() {
    let server = login_server().await;
    member(&server, Access::Write).await;
    let pool = server.db.pool.clone();
    let id = alices_id(&pool).await;
    identities::link(&pool, &id, "example", "subject-1", EMAIL, Utc::now())
        .await
        .expect("link an identity");
    let app = std::sync::Arc::clone(&server.app);
    let runtime = tokio::runtime::Handle::current();
    let journey_pool = pool.clone();
    let ran = drive(console_base(&server), move |ui| {
        ui.sign_in_password(EMAIL, PASSWORD);
        open_account(ui);
        ui.wait_text("[data-test=ceiling-main]", "main");
        ui.wait_text("#ceiling-table", "write");
        assert!(!ui.text("#ceiling-table").contains("other"));
        // The journey's own sign-in is the latest.
        ui.wait_text("#sign-in-table", "password");
        ui.wait_text("[data-test=identity-example]", EMAIL);
        ui.click("[data-test=identity-unlink-example]");
        ui.click("#confirm-ok");
        ui.wait_text("#identity-list", "No linked accounts");
        // An admin entitles alice to `other` mid-session: the page shows
        // the ceiling /me gives now, not the one she signed in with.
        runtime.block_on(async {
            crate::support::server::applied(&app, async {
                ceiling::entitle(
                    &journey_pool,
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
        });
        ui.click("a[data-nav=my-keys]");
        ui.wait_visible("#my-keys-table");
        ui.click("a[data-nav=account]");
        ui.wait_text("[data-test=ceiling-other]", "other");
    })
    .await;
    if !ran {
        return;
    }
    let left = identities::list(&pool, &id).await.expect("list");
    assert!(left.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_bad_credential_at_finish_shows_the_reason_and_keeps_the_session() {
    let server = login_server().await;
    member(&server, Access::Write).await;
    let id = alices_id(&server.db.pool).await;
    let ran = drive(console_base(&server), |ui| {
        ui.sign_in_password(EMAIL, PASSWORD);
        let _authenticator = ui.virtual_authenticator();
        open_account(ui);
        ui.wait_text("#passkey-list", "No passkeys yet");
        // The page's own fetch, wrapped: the finish request's client data
        // claims a sign-in (`webauthn.get`), so the server cannot verify it.
        ui.eval(
            "() => { const original = window.fetch; \
                 const b64 = text => btoa(text).replace(/\\+/g, '-').replace(/\\//g, '_').replace(/=+$/, ''); \
                 const unb64 = text => atob(text.replace(/-/g, '+').replace(/_/g, '/')); \
                 window.fetch = (url, init) => { \
                     if (String(url).endsWith('/register/finish')) { \
                         const body = JSON.parse(init.body); \
                         const data = unb64(body.response.clientDataJSON).replace('webauthn.create', 'webauthn.get'); \
                         body.response.clientDataJSON = b64(data); \
                         init = { ...init, body: JSON.stringify(body) }; \
                     } \
                     return original(url, init); }; \
                 return true; }",
            json!(null),
        );
        ui.fill("#passkey-name", "laptop");
        ui.click("#passkey-add");
        ui.wait_text("#toasts", "could not be registered");
        // Still signed in: a bad credential is not a 401.
        assert!(!ui.page.is_visible("#login").expect("visible"));
        assert_eq!(ui.eval(SESSION_STATUS, json!(null)), json!(200));
        ui.wait_text("#whoami", "alice");
        ui.wait_text("#passkey-list", "No passkeys yet");
    })
    .await;
    if !ran {
        return;
    }
    let stored = passkeys::list(&server.db.pool, &id).await.expect("list");
    assert!(stored.is_empty());
}

/// The Account page's loaded marker comes only after the slowest section
/// has drawn (issue #373): a journey that waits for it never clicks a
/// control that is about to move.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_account_page_marks_itself_loaded_after_its_slowest_section() {
    let server = login_server().await;
    member(&server, Access::Write).await;
    let id = alices_id(&server.db.pool).await;
    another_session(&server.db.pool, &id, "phone browser").await;
    drive(console_base(&server), |ui| {
        ui.sign_in_password(EMAIL, PASSWORD);
        // The session list is held back; every other section draws.
        ui.hold_next("GET", "/me/sessions");
        // raw-open: the held read keeps the page unloaded on purpose.
        ui.open("/account");
        ui.wait_text("#passkey-list", "No passkeys yet");
        ui.wait_visible("#sign-in-table");
        ui.wait_text("#identity-list", "No linked accounts");
        assert!(
            !ui.present("#main .view[data-loaded=true]"),
            "the page is not loaded while the session list is still unread"
        );
        assert!(!ui.present("#session-table"));
        ui.release_held();
        wait_loaded(ui);
        // The marker came with the list.
        assert!(ui.present("#session-table"));
        ui.wait_text("#session-table", "phone browser");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_member_links_an_identity_and_keeps_their_other_sessions() {
    let provider = idp::start().await;
    provider.will_issue("subject-1", Some("alice@id.example.com"), Some(true));
    let server = oidc_server(&provider).await;
    member(&server, Access::Write).await;
    let pool = &server.db.pool;
    let id = alices_id(pool).await;
    another_session(pool, &id, "phone browser").await;
    let ran = drive(console_base(&server), |ui| {
        ui.sign_in_password(EMAIL, PASSWORD);
        // Every section has drawn before anything is clicked: each one moves
        // the controls below it, and the phone's row proves the second
        // session existed when the page first read the list (issue #373).
        open_account(ui);
        ui.wait_text("#session-table", "phone browser");
        ui.wait_text("[data-test=identity-link-example]", "Link Example ID");
        ui.click("#identity-keep-sessions");
        // The link's request reads the box when it is sent: a click that
        // did not tick it would end the phone's session, and the journey
        // would only notice at the end, as a missing row.
        ui.wait_checked("#identity-keep-sessions");
        ui.click("[data-test=identity-link-example]");
        // Off to the provider, which signs in at once and sends the browser
        // to the callback, which links and comes back to the Account page.
        ui.wait_text("[data-test=identity-example]", "alice@id.example.com");
        // The new page: wait for all of it, then the list it drew.
        wait_loaded(ui);
        assert_eq!(
            ui.eval("() => location.pathname + location.hash", json!(null)),
            json!("/ui/#/account")
        );
        assert!(!ui
            .page
            .is_visible("[data-test=identity-link-example]")
            .expect("visible"));
        // "Keep me signed in elsewhere" was ticked.
        ui.wait_text("#session-table", "phone browser");
    })
    .await;
    if !ran {
        return;
    }
    let linked = identities::list(pool, &id).await.expect("list identities");
    assert_eq!(linked.len(), 1);
    assert_eq!(linked[0].provider, "example");
    assert_eq!(linked[0].email_at_link, "alice@id.example.com");
    let sessions = user_sessions::list(pool, &id, None)
        .await
        .expect("list sessions");
    assert_eq!(sessions.len(), 2, "the phone's session is kept");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refused_link_shows_the_reason_and_stays_on_the_page() {
    let provider = idp::start().await;
    // Discovery fails, so the server cannot start the link (503).
    provider
        .discovery_down
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let server = oidc_server(&provider).await;
    member(&server, Access::Write).await;
    let id = alices_id(&server.db.pool).await;
    let ran = drive(console_base(&server), |ui| {
        ui.sign_in_password(EMAIL, PASSWORD);
        open_account(ui);
        ui.click("[data-test=identity-link-example]");
        ui.wait_text("#toasts", "discovery for example failed");
        assert_eq!(
            ui.eval("() => location.pathname + location.hash", json!(null)),
            json!("/ui/#/account")
        );
        assert!(ui
            .page
            .is_visible("[data-test=identity-link-example]")
            .expect("visible"));
        assert_eq!(ui.eval(SESSION_STATUS, json!(null)), json!(200));
    })
    .await;
    if !ran {
        return;
    }
    let linked = identities::list(&server.db.pool, &id).await.expect("list");
    assert!(linked.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn my_grants_and_account_say_so_to_a_key() {
    let server = login_server().await;
    let key = server
        .key("console-reader", Access::Read, &["main"], Some("main"))
        .await;
    drive(console_base(&server), move |ui| {
        ui.login(&key);
        assert!(!ui
            .page
            .is_visible("a[data-nav=my-grants]")
            .expect("visible"));
        assert!(!ui.page.is_visible("a[data-nav=account]").expect("visible"));
        ui.open("/my-grants");
        ui.wait_text("#my-grants-denied", "signed in with their account");
        // raw-open: a key's session is refused the page; it never loads.
        ui.open("/account");
        ui.wait_text("#account-denied", "signed in with their account");
        assert!(!ui.page.is_visible("#password-form").expect("visible"));
    })
    .await;
}

/// alice's `#account-display-name` value.
const DISPLAY_NAME_VALUE: &str = "() => document.querySelector('#account-display-name').value";

/// The value of the input `selector`.
fn input_value(ui: &Ui, selector: &str) -> serde_json::Value {
    ui.eval(
        "(selector) => document.querySelector(selector).value",
        json!(selector),
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_member_edits_their_display_name_and_an_over_long_one_is_refused() {
    let server = login_server().await;
    member(&server, Access::Write).await;
    let pool = &server.db.pool;
    crate::support::server::applied(&server.app, async {
        users::set_display_name(
            pool,
            "alice",
            &DisplayName::parse("Alice Example").expect("a display name"),
            &AuditActor::cli(),
            Utc::now(),
        )
        .await
        .expect("name alice");
    })
    .await;
    let too_long = "x".repeat(81);
    let ran = drive(console_base(&server), move |ui| {
        ui.sign_in_password(EMAIL, PASSWORD);
        ui.wait_text("#whoami", "Alice Example - write");
        open_account(ui);
        ui.wait_visible("#account-display-name");
        assert_eq!(ui.eval(DISPLAY_NAME_VALUE, json!(null)), "Alice Example");
        // The slug stays visible as an id, apart from the name.
        assert_eq!(
            ui.wait_text("#account-id", "Account ID: alice").trim(),
            "Account ID: alice"
        );
        ui.fill("#account-display-name", "Alice B");
        ui.click("#account-display-name-save");
        ui.wait_text("#toasts", "Display name saved");
        ui.wait_text("#whoami", "Alice B - write");
        ui.page
            .reload(rustwright::GotoOptions::default())
            .expect("reload");
        ui.wait_text("#whoami", "Alice B - write");
        ui.wait_visible("#account-display-name");
        assert_eq!(ui.eval(DISPLAY_NAME_VALUE, json!(null)), "Alice B");
        ui.fill("#account-display-name", &too_long);
        ui.click("#account-display-name-save");
        ui.wait_text("#toasts", "longer than 80 characters");
        ui.wait_text("#whoami", "Alice B - write");
    })
    .await;
    if !ran {
        return;
    }
    let stored = users::find(pool, "alice").await.expect("alice");
    assert_eq!(
        stored.display_name, "Alice B",
        "the refused name was not stored"
    );
}

/// A non-admin `bob` who owns the shared team `acme` ("Acme", with a
/// catalog so he reaches one) and a plain member `carol` of it. Both sign
/// in with [`PASSWORD`] and `<name>@example.com`.
pub(crate) async fn acme_with_owner_and_member(server: &TestServer) {
    let pool = &server.db.pool;
    server
        .user_with_password("bob", "bob@example.com", PASSWORD)
        .await;
    server
        .user_with_password("carol", "carol@example.com", PASSWORD)
        .await;
    let acme = teams::NewTeam {
        name: "acme",
        display_name: &DisplayName::parse("Acme").expect("a display name"),
        owner: "bob",
    };
    teams::create(pool, &acme, &AuditActor::cli(), Utc::now())
        .await
        .expect("create acme");
    teams::set_member(
        pool,
        &teams::Membership {
            team: "acme",
            user: "carol",
            role: teams::Role::Member,
        },
        &AuditActor::cli(),
        Utc::now(),
    )
    .await
    .expect("add carol");
    crate::support::server::applied(&server.app, async {
        crate::support::stores::create_catalog(
            pool,
            &okf_mcp::store::catalogs::NewCatalog {
                name: "acme-notes",
                display_name: &DisplayName::default(),
                description: "",
                owner_team: "acme",
            },
            &AuditActor::cli(),
            Utc::now(),
        )
        .await
        .expect("create acme's catalog");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_non_admin_team_owner_renames_their_team_from_account() {
    let server = login_server().await;
    acme_with_owner_and_member(&server).await;
    let ran = drive(console_base(&server), |ui| {
        ui.sign_in_password("bob@example.com", PASSWORD);
        open_account(ui);
        ui.wait_visible("#account-team-acme");
        assert_eq!(input_value(ui, "#account-team-acme"), "Acme");
        ui.fill("#account-team-acme", "Acme Ltd");
        ui.click("#account-team-acme-save");
        ui.wait_text("#toasts", "Team name saved");
        ui.page
            .reload(rustwright::GotoOptions::default())
            .expect("reload");
        ui.wait_visible("#account-team-acme");
        assert_eq!(input_value(ui, "#account-team-acme"), "Acme Ltd");
        // The personal team is named after bob: listed, with no editor.
        let personal = ui.wait_text("[data-test=owned-team-bob]", "Named after you");
        assert!(personal.contains("Named after you"));
        assert!(!ui.page.is_visible("#account-team-bob").expect("visible"));
    })
    .await;
    if !ran {
        return;
    }
    let team = teams::find(&server.db.pool, "acme").await.expect("acme");
    assert_eq!(team.display_name, "Acme Ltd");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_member_who_is_not_an_owner_sees_the_team_but_no_editor() {
    let server = login_server().await;
    acme_with_owner_and_member(&server).await;
    let ran = drive(console_base(&server), |ui| {
        ui.sign_in_password("carol@example.com", PASSWORD);
        open_account(ui);
        // The team is listed in Profile by its label.
        ui.wait_text("#account-facts", "Acme");
        ui.wait_text("[data-test=owned-team-carol]", "Named after you");
        assert!(!ui.page.is_visible("#account-team-acme").expect("visible"));
        assert!(!ui.text("#account-owned-list").contains("Acme"));
    })
    .await;
    if !ran {
        return;
    }
    let team = teams::find(&server.db.pool, "acme").await.expect("acme");
    assert_eq!(team.display_name, "Acme", "nothing was sent");
}

/// The ceiling table's rows, in order.
fn ceiling_rows(ui: &Ui) -> Vec<String> {
    serde_json::from_value(ui.eval(
        "() => [...document.querySelectorAll('#ceiling-table [data-test^=ceiling-]')] \
         .map(cell => cell.dataset.test.slice('ceiling-'.length))",
        json!(null),
    ))
    .expect("names")
}

/// Issue #736: the Account page shows the ceiling a page at a time with
/// Load more and a Find box. Its committed cursor survives an overtaken
/// and a failed read (lessons.md): a Find answered late is dropped, a newer
/// one that fails keeps the rows drawn and their Load more, marked
/// possibly out of date, and Load more then appends the next page once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_ceiling_is_paged_with_a_find_box() {
    let server = login_server().await;
    member(&server, Access::Write).await;
    crate::ui_e2e::self_service::seed_alices_catalogs(&server, 150).await;
    drive(console_base(&server), |ui| {
        ui.sign_in_password(EMAIL, PASSWORD);
        open_account(ui);
        ui.wait_visible("[data-test=ceiling-c00001]");
        ui.wait_visible("#ceiling-more");
        assert_eq!(ceiling_rows(ui).len(), 100, "one page");
        // A Find answered late, overtaken by a newer one that fails.
        ui.hold_answer("GET", "prefix=c001", || ui.fill("#ceiling-find", "c001"));
        ui.fail_next("GET", "prefix=c0012", 503, "try again");
        ui.fill("#ceiling-find", "c0012");
        ui.wait_visible("#ceiling-stale");
        ui.release_held();
        let rows = ceiling_rows(ui);
        assert_eq!(rows.len(), 100, "the committed page stays: {rows:?}");
        assert_eq!(rows[0], "c00001");
        ui.wait_visible("#ceiling-more");
        ui.click("#ceiling-more");
        ui.wait_visible("[data-test=ceiling-main]");
        let rows = ceiling_rows(ui);
        let unique: std::collections::BTreeSet<&String> = rows.iter().collect();
        assert_eq!(rows.len(), 151, "appended once: {rows:?}");
        assert_eq!(unique.len(), 151);
        assert!(!ui.page.is_visible("#ceiling-more").expect("visible"));
        // A Find that answers narrows the list.
        ui.fill("#ceiling-find", "c0012");
        ui.wait_text_gone("#ceiling-table", "c00001");
        assert_eq!(ceiling_rows(ui).len(), 10);
        ui.fill("#ceiling-find", "zz");
        ui.wait_text("#ceiling-table", "No catalog of yours starts with zz");
    })
    .await;
}

/// How many users called `alice` exist.
async fn alices(pool: &sqlx::PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM users WHERE name = 'alice'")
        .fetch_one(pool)
        .await
        .expect("count alice")
}

/// Whether the element `selector` names is disabled.
fn disabled(ui: &Ui, selector: &str) -> bool {
    ui.eval(
        "(selector) => document.querySelector(selector)?.disabled === true",
        json!(selector),
    ) == json!(true)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_member_deletes_their_account_with_their_password_and_is_signed_out() {
    let server = login_server().await;
    member(&server, Access::Write).await;
    let ran = drive(console_base(&server), |ui| {
        ui.sign_in_password(EMAIL, PASSWORD);
        open_account(ui);
        ui.wait_visible("#account-delete-password");
        ui.fill("#account-delete-password", PASSWORD);
        // The deletion is held, so the page is seen while it runs.
        ui.hold_next("DELETE", "/api/v1/me");
        ui.click("#account-delete");
        ui.wait_visible("#confirm-typed");
        ui.fill("#confirm-typed", "alice");
        ui.click("#confirm-ok");
        // While it runs the button is disabled, so a second click sends
        // nothing.
        ui.wait_visible("#account-delete");
        assert!(disabled(ui, "#account-delete"), "disabled while it runs");
        assert!(ui.click_twice("#account-delete"), "still disabled");
        ui.release_held();
        assert_eq!(ui.held_matches(), 1, "one deletion was sent");
        ui.wait_visible("#login");
        ui.wait_visible("#login-error");
        ui.wait_text("#login-error", "Your account was deleted");
        // The session cookie went with the account.
        assert_eq!(ui.eval(SESSION_STATUS, json!(null)), json!(401));
    })
    .await;
    if !ran {
        return;
    }
    assert_eq!(alices(&server.db.pool).await, 0, "the account is gone");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refused_deletion_shows_the_reason_and_keeps_the_page() {
    let server = login_server().await;
    member(&server, Access::Write).await;
    let pool = server.db.pool.clone();
    // alice's personal team owns `main`: the deletion rules refuse.
    sqlx::query(
        "UPDATE catalogs SET owner_team_id = (SELECT id FROM teams WHERE name = 'alice') \
         WHERE name = 'main'",
    )
    .execute(&pool)
    .await
    .expect("give alice's team main");
    let ran = drive(console_base(&server), |ui| {
        ui.sign_in_password(EMAIL, PASSWORD);
        open_account(ui);
        ui.wait_visible("#account-delete-password");
        ui.fill("#account-delete-password", PASSWORD);
        ui.click("#account-delete");
        ui.wait_visible("#confirm-typed");
        ui.fill("#confirm-typed", "alice");
        ui.click("#confirm-ok");
        // The 409's reason, on the page (not only a toast), and the page and
        // its controls stay.
        ui.wait_visible("#account-delete-reason");
        ui.wait_text("#account-delete-reason", "owns catalog(s) \"main\"");
        ui.wait_visible("#account-delete");
        assert!(!disabled(ui, "#account-delete"), "usable again");
        assert!(!ui.page.is_visible("#login").expect("visible"));
        assert_eq!(ui.eval(SESSION_STATUS, json!(null)), json!(200));
        // A wrong password replaces the reason with its own.
        ui.fill("#account-delete-password", "not the password at all");
        ui.click("#account-delete");
        ui.wait_visible("#confirm-typed");
        ui.fill("#confirm-typed", "alice");
        ui.click("#confirm-ok");
        ui.wait_text("#account-delete-reason", "the password is incorrect");
    })
    .await;
    if !ran {
        return;
    }
    assert_eq!(alices(&pool).await, 1, "the account stays");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_member_confirms_with_a_passkey_and_deletes_their_account() {
    let server = login_server().await;
    member(&server, Access::Write).await;
    let ran = drive(console_base(&server), |ui| {
        ui.sign_in_password(EMAIL, PASSWORD);
        let _authenticator = ui.virtual_authenticator();
        open_account(ui);
        ui.wait_text("#passkey-list", "No passkeys yet");
        ui.fill("#passkey-name", "laptop");
        ui.click("#passkey-add");
        ui.wait_visible("[data-test=passkey-laptop]");
        // The passkey just added confirms the deletion.
        ui.wait_visible("#account-delete-passkey");
        ui.click("#account-delete-passkey");
        ui.wait_visible("#confirm-typed");
        ui.fill("#confirm-typed", "alice");
        ui.click("#confirm-ok");
        ui.wait_visible("#login");
        ui.wait_text("#login-error", "Your account was deleted");
    })
    .await;
    if !ran {
        return;
    }
    assert_eq!(alices(&server.db.pool).await, 0, "the account is gone");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_oidc_only_member_re_authenticates_at_the_provider_and_deletes_their_account() {
    let provider = idp::start().await;
    provider.will_issue("subject-1", Some(EMAIL), Some(true));
    let server = oidc_server(&provider).await;
    member(&server, Access::Write).await;
    let pool = server.db.pool.clone();
    // alice has no password and no passkey: only the provider's sign-in,
    // which links its identity by her verified email.
    sqlx::query("UPDATE users SET password_hash = NULL WHERE name = 'alice'")
        .execute(&pool)
        .await
        .expect("remove alice's password");
    let ran = drive(console_base(&server), |ui| {
        ui.page
            .goto(
                &format!("{}/signin?return_to=%2Fui%2F%23%2Faccount", ui.base),
                GotoOptions::default(),
            )
            .expect("open the sign-in page");
        ui.click("#signin-oidc-example");
        ui.wait_booted();
        wait_loaded(ui);
        // No password box, no passkey button and no "set one first" note:
        // the linked account is the way to confirm.
        ui.wait_visible("[data-test=identity-example]");
        ui.wait_visible("#account-delete-reauth-example");
        ui.wait_text(
            "#account-delete-reauth-example",
            "Re-authenticate with Example ID",
        );
        assert!(!ui.present("#account-delete-password"));
        assert!(!ui.present("#account-delete-needs-proof"));
        // Off to the provider, which re-authenticates at once (its
        // `auth_time` is now) and sends the browser back to the callback,
        // which keeps the proof and returns to the Account page.
        ui.click("#account-delete-reauth-example");
        ui.wait_visible("#account-delete-reauthed");
        wait_loaded(ui);
        assert_eq!(
            ui.eval("() => location.pathname + location.hash", json!(null)),
            json!("/ui/#/account")
        );
        // Still signed in, and nothing deleted yet.
        assert_eq!(ui.eval(SESSION_STATUS, json!(null)), json!(200));
        ui.click("#account-delete-oidc");
        ui.wait_visible("#confirm-typed");
        ui.fill("#confirm-typed", "alice");
        ui.click("#confirm-ok");
        ui.wait_visible("#login");
        ui.wait_text("#login-error", "Your account was deleted");
        assert_eq!(ui.eval(SESSION_STATUS, json!(null)), json!(401));
    })
    .await;
    if !ran {
        return;
    }
    assert_eq!(alices(&pool).await, 0, "the account is gone");
    // The provider was asked for a fresh login, once: for the re-authentication.
    let fresh = provider
        .authorizations()
        .iter()
        .filter(|query| query.get("prompt").map(String::as_str) == Some("login"))
        .count();
    assert_eq!(fresh, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_provider_that_does_not_vouch_for_a_fresh_sign_in_gets_sign_out_and_in_guidance() {
    let provider = idp::start().await;
    provider.will_issue("subject-1", Some(EMAIL), Some(true));
    let server = oidc_server(&provider).await;
    member(&server, Access::Write).await;
    let pool = server.db.pool.clone();
    sqlx::query("UPDATE users SET password_hash = NULL WHERE name = 'alice'")
        .execute(&pool)
        .await
        .expect("remove alice's password");
    let idp_handle = provider.clone();
    let ran = drive(console_base(&server), move |ui| {
        ui.page
            .goto(
                &format!("{}/signin?return_to=%2Fui%2F%23%2Faccount", ui.base),
                GotoOptions::default(),
            )
            .expect("open the sign-in page");
        ui.click("#signin-oidc-example");
        ui.wait_booted();
        wait_loaded(ui);
        // A provider that ignores max_age and sends no auth_time.
        idp_handle.will_authenticate(idp::AuthTime::Absent);
        ui.wait_visible("#account-delete-reauth-example");
        ui.click("#account-delete-reauth-example");
        // Back from the provider, the page asks the server what waits for
        // this session and shows the guidance at once: no delete button, no
        // typed confirmation, no deletion attempted (issue #1099).
        ui.wait_visible("#account-delete-reason");
        wait_loaded(ui);
        // Any deletion request from here on is held and counted.
        ui.hold_next("DELETE", "/api/v1/me");
        ui.wait_text(
            "#account-delete-reason",
            "Example ID did not confirm a fresh sign-in",
        );
        ui.wait_text(
            "#account-delete-reason",
            "sign out of Example ID, sign back in, then try again",
        );
        let reason = ui.eval(
            "() => document.querySelector('#account-delete-reason').textContent",
            json!(null),
        );
        let reason = reason.as_str().expect("text").to_string();
        assert!(
            !reason.contains("subject-1") && !reason.contains("127.0.0.1"),
            "{reason}"
        );
        assert_eq!(
            ui.eval(
                "() => document.querySelector('#account-delete-reason').dataset.kind",
                json!(null)
            ),
            json!("ReauthStale")
        );
        // The guidance came with the retry button, not the delete button.
        ui.wait_text("#account-delete-reauth-example", "Try again");
        assert!(!ui.present("#account-delete-oidc"));
        assert!(!ui.present("#account-delete-reauthed"));
        assert_eq!(ui.held_matches(), 0, "no deletion was attempted");
        // The person signs back in at the provider, which now vouches for it.
        idp_handle.will_authenticate(idp::AuthTime::Honest);
        ui.click("#account-delete-reauth-example");
        ui.wait_visible("#account-delete-oidc");
        wait_loaded(ui);
        ui.wait_hidden("#account-delete-reason");
        ui.click("#account-delete-oidc");
        ui.fill("#confirm-typed", "alice");
        ui.click("#confirm-ok");
        ui.wait_visible("#login");
        ui.wait_text("#login-error", "Your account was deleted");
    })
    .await;
    if !ran {
        return;
    }
    assert_eq!(alices(&pool).await, 0, "the retry deleted the account");
}

/// What the page remembers across the provider's redirect, set by hand so
/// a journey can arm a hook on the status read first: a full-page return
/// would drop it. Then leaves the Account page and comes back, which draws
/// it again exactly as the return does (same document, so the hook stays).
///
/// # Arguments
/// * `ui` - the browser the journey drives.
fn return_from_the_provider(ui: &Ui) {
    ui.eval(
        "() => sessionStorage.setItem('okf:delete-reauth', 'example')",
        json!(null),
    );
    // A hash change, not `ui.open`, whose navigation may reload the page
    // and drop a hook armed on it.
    ui.eval("() => { location.hash = '#/'; }", json!(null));
    ui.wait_hidden("#main .view[data-loaded=true]");
    ui.eval("() => { location.hash = '#/account'; }", json!(null));
}

/// The status read the page makes on its return from the provider.
const REAUTH_STATUS: &str = "/api/v1/me/identities/example/reauth";

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_return_from_the_provider_waits_for_the_status_and_falls_back_when_it_fails() {
    let provider = idp::start().await;
    provider.will_issue("subject-1", Some(EMAIL), Some(true));
    let server = oidc_server(&provider).await;
    member(&server, Access::Write).await;
    let pool = server.db.pool.clone();
    sqlx::query("UPDATE users SET password_hash = NULL WHERE name = 'alice'")
        .execute(&pool)
        .await
        .expect("remove alice's password");
    let ran = drive(console_base(&server), |ui| {
        ui.page
            .goto(
                &format!("{}/signin?return_to=%2Fui%2F%23%2Faccount", ui.base),
                GotoOptions::default(),
            )
            .expect("open the sign-in page");
        ui.click("#signin-oidc-example");
        ui.wait_booted();
        wait_loaded(ui);

        // While the status read is held, the page only says it is checking:
        // no delete button, and no retry button either.
        ui.hold_next("GET", REAUTH_STATUS);
        return_from_the_provider(ui);
        ui.wait_visible("#account-delete-checking");
        assert!(!ui.present("#account-delete-oidc"));
        assert!(!ui.present("#account-delete-reauth-example"));
        // The server has nothing waiting (no re-authentication was made), so
        // the answer is `none`: the plain re-authentication button comes back.
        ui.release_held();
        wait_loaded(ui);
        ui.wait_text(
            "#account-delete-reauth-example",
            "Re-authenticate with Example ID",
        );
        assert!(!ui.present("#account-delete-checking"));
        assert!(!ui.present("#account-delete-oidc"));

        // A status read that fails leaves the old behaviour: the delete
        // button, whose own answer then says what is wrong.
        ui.fail_next("GET", REAUTH_STATUS, 503, "the status is unavailable");
        return_from_the_provider(ui);
        ui.wait_visible("#account-delete-oidc");
        wait_loaded(ui);
        assert!(!ui.present("#account-delete-checking"));
        assert!(!ui.present("#account-delete-reauth-example"));
    })
    .await;
    if !ran {
        return;
    }
    assert_eq!(alices(&pool).await, 1, "nothing was deleted");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn no_deletion_control_shows_before_the_account_read_answers() {
    let server = login_server().await;
    member(&server, Access::Write).await;
    let id = alices_id(&server.db.pool).await;
    alices_passkey(&server.db.pool, &id, "laptop").await;
    let ran = drive(console_base(&server), |ui| {
        ui.sign_in_password(EMAIL, PASSWORD);
        // The account read is held; the passkey list answers first.
        ui.hold_next("GET", "/api/v1/me");
        // raw-open: the held read keeps the page unloaded on purpose.
        ui.open("/account");
        ui.wait_visible("[data-test=passkey-laptop]");
        assert!(
            !ui.present("#account-delete-passkey"),
            "no passkey control before the account id is known"
        );
        assert!(!ui.present("#account-delete"), "no password control either");
        ui.wait_visible("#account-delete-loading");
        // Once it answers, both controls are drawn, and the confirmation
        // still wants the account id typed.
        ui.release_held();
        ui.wait_visible("#account-delete-passkey");
        ui.wait_visible("#account-delete");
        ui.click("#account-delete-passkey");
        ui.wait_visible("#confirm-typed");
        assert!(disabled(ui, "#confirm-ok"), "the id must be typed first");
        ui.click("#confirm-cancel");
        ui.wait_hidden("#confirm-typed");
    })
    .await;
    if !ran {
        return;
    }
    assert_eq!(alices(&server.db.pool).await, 1, "nothing was deleted");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_failed_account_read_draws_no_deletion_control() {
    let server = login_server().await;
    member(&server, Access::Write).await;
    let id = alices_id(&server.db.pool).await;
    alices_passkey(&server.db.pool, &id, "laptop").await;
    let ran = drive(console_base(&server), |ui| {
        ui.sign_in_password(EMAIL, PASSWORD);
        ui.fail_next("GET", "/api/v1/me", 503, "the account could not be read");
        // A failed read still settles, so the page does set its marker.
        open_account(ui);
        ui.wait_visible("[data-test=passkey-laptop]");
        assert!(
            !ui.present("#account-delete-passkey"),
            "no passkey control without the account id"
        );
        assert!(!ui.present("#account-delete"));
        ui.wait_visible("#account-delete-loading");
    })
    .await;
    if !ran {
        return;
    }
    assert_eq!(alices(&server.db.pool).await, 1, "nothing was deleted");
}

/// The journeys' own source, for the guard below.
const THIS_FILE: &str = include_str!("account.rs");

/// A journey opens the Account page through `open_account`, which waits for
/// the whole page; a raw `ui.open("/account")` is for a page that must not
/// be loaded, and says why in a `// raw-open:` comment on the line before.
/// This keeps a new journey from acting on a half-drawn page (issue #785).
#[test]
fn every_raw_open_of_the_account_page_says_why_it_skips_the_wait() {
    // Whole-line match, so this guard's own text never counts.
    let call = r#"ui.open("/account");"#;
    let lines: Vec<&str> = THIS_FILE.lines().collect();
    let bare: Vec<usize> = lines
        .iter()
        .enumerate()
        .filter(|(index, line)| {
            line.trim() == call
                && !lines[index.saturating_sub(1)]
                    .trim_start()
                    .starts_with("// raw-open:")
        })
        .map(|(index, _)| index + 1)
        .collect();
    assert!(
        bare.is_empty(),
        "use open_account, or explain with a `// raw-open:` comment; lines {bare:?}"
    );
}
