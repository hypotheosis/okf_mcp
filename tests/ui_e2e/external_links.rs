//! The console's `[[external_links]]` (issue #1522): a "Companion apps" group
//! in the sidebar for anyone signed in, by account or by key, drawn from
//! `GET /api/v1/whoami` with the names as text and the URLs as plain
//! `https` links; and nothing at all when none are configured.

use okf_mcp::config::{Config, ExternalLinkConfig};
use okf_mcp::store::keys::Access;
use serde_json::json;

use crate::support::server::{files, TestServer};
use crate::ui_e2e::harness::{drive, Ui};
use crate::ui_e2e::self_service::{console_base, member, EMAIL, PASSWORD};

/// A name that would be markup if the console built HTML from it.
const MARKUP_NAME: &str = "Wiki <b id=\"injected\">now</b>";

/// A login server (a `public_url`, so account sign-in exists) with the given
/// `(name, url)` links configured.
async fn server_with_links(links: &[(&str, &str)]) -> TestServer {
    let links: Vec<ExternalLinkConfig> = links
        .iter()
        .map(|(name, url)| ExternalLinkConfig {
            name: (*name).to_string(),
            url: (*url).to_string(),
        })
        .collect();
    TestServer::start_with(
        vec![("main", files(&[("index.md", "# Main\n")]))],
        move |base| Config {
            public_url: Some(base.replace("127.0.0.1", "localhost")),
            external_links: links,
            ..Config::default()
        },
    )
    .await
}

/// Waits until the shell knows who is signed in, which is when it draws the
/// links (or leaves them out), in the same synchronous pass.
fn wait_settled(ui: &Ui) {
    ui.wait_text("#whoami", " - ");
}

/// Every companion link as `[text, href, target, rel]`, in page order.
fn companion_links(ui: &Ui) -> serde_json::Value {
    ui.eval(
        "() => [...document.querySelectorAll('#external-links a')] \
         .map(a => [a.textContent, a.getAttribute('href'), a.target, a.rel])",
        json!(null),
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn configured_links_show_for_an_account_and_for_a_key_with_names_as_text() {
    let server = server_with_links(&[
        (MARKUP_NAME, "https://wiki.example.com/start?a=1&b=2"),
        ("Billing", "https://billing.example.com/"),
    ])
    .await;
    member(&server, Access::Read).await;
    let key = server
        .key("console-reader", Access::Read, &["main"], Some("main"))
        .await;
    let expected = json!([
        [
            MARKUP_NAME,
            "https://wiki.example.com/start?a=1&b=2",
            "_blank",
            "noopener noreferrer"
        ],
        [
            "Billing",
            "https://billing.example.com/",
            "_blank",
            "noopener noreferrer"
        ],
    ]);

    let want = expected.clone();
    drive(console_base(&server), move |ui| {
        // Signed out: the login card shows no links.
        ui.open("");
        ui.wait_visible("#signin-form");
        assert!(!ui.present("#external-links"));

        ui.sign_in_password(EMAIL, PASSWORD);
        wait_settled(ui);
        ui.wait_visible("#external-links");
        ui.wait_text("#external-links .nav-group-label", "Companion apps");
        assert_eq!(companion_links(ui), want);
        // The name is text: no element was made from it.
        assert!(!ui.present("#injected"));
        // The links are in the shell, so they stay on every page.
        ui.click("a[data-nav=account]");
        ui.wait_visible("#main .view[data-loaded=true]");
        ui.wait_visible("#external-links");
        // Signing out and in again does not draw them twice.
        ui.click("#signout");
        ui.wait_visible("#signin-form");
        ui.sign_in_password(EMAIL, PASSWORD);
        wait_settled(ui);
        assert_eq!(companion_links(ui), want);
    })
    .await;
    drive(console_base(&server), move |ui| {
        ui.login(&key);
        wait_settled(ui);
        ui.wait_visible("#external-links");
        assert_eq!(companion_links(ui), expected);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn with_no_links_configured_the_sidebar_has_no_companion_group() {
    let server = server_with_links(&[]).await;
    member(&server, Access::Read).await;

    drive(console_base(&server), |ui| {
        ui.sign_in_password(EMAIL, PASSWORD);
        wait_settled(ui);
        assert!(!ui.present("#external-links"));
        assert!(!ui.present(".external-link"));
    })
    .await;
}
