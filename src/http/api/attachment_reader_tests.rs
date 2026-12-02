//! The reader's attachment routes (plan Task 16, issue #1384): the concept
//! API's `attachments` list and `GET /api/v1/catalogs/{catalog}/attachments/{*path}`,
//! which answers `303` to the link `get_attachment` mints.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode};
use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;

use crate::attachments::manifest::{Digest, Manifest};
use crate::attachments::testing::{fixture, Fixture};
use crate::http::api::testing::{Browser, Payload};
use crate::http::router;
use crate::mcp::attachments::{attach_inline, AttachInlineParams};
use crate::mcp::changesets::{publish, PublishParams};
use crate::mcp::testing::open;
use crate::store::keys::Access;
use crate::write_attachment_tests::fixtures;

/// The first bytes of a PNG file: sniffed as `image/png`, not as text.
const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR\x00\x00\x00\x01";

/// What a request answered.
struct Reply {
    status: StatusCode,
    headers: HeaderMap,
    body: Vec<u8>,
}

impl Reply {
    /// The header `name` as text, or `""` when absent.
    fn header(&self, name: &str) -> &str {
        self.headers
            .get(name)
            .map_or("", |value| value.to_str().expect("an ascii header"))
    }
}

/// `GET`s `uri` through the whole router, with `key` as a bearer token.
async fn get(fx: &Fixture, uri: &str, key: Option<&str>) -> Reply {
    let mut request = Request::builder().uri(uri);
    if let Some(key) = key {
        request = request.header("authorization", format!("Bearer {key}"));
    }
    let response = router(Arc::clone(&fx.test.app), &CancellationToken::new())
        .oneshot(request.body(Body::empty()).expect("a request"))
        .await
        .expect("the router answers");
    let status = response.status();
    let headers = response.headers().clone();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the body")
        .to_vec();
    Reply {
        status,
        headers,
        body,
    }
}

/// A read key of the fixture's user on `pg`.
async fn reader(fx: &Fixture) -> String {
    crate::mcp::testing::stored_secret_of(
        &fx.test,
        crate::db::TEST_USER,
        "reader",
        Access::Read,
        &["pg"],
        false,
    )
    .await
}

/// Stages `bytes` as `name` of `a.md` in a changeset of its own and publishes it.
async fn publish_file(fx: &Fixture, name: &str, bytes: &[u8]) {
    let handle = open(&fx.ctx).await;
    let text = std::str::from_utf8(bytes).ok().map(str::to_string);
    let base64 = text.is_none().then(|| STANDARD.encode(bytes));
    attach_inline(
        &fx.ctx,
        AttachInlineParams {
            changeset: handle.clone(),
            concept: "a.md".to_string(),
            filename: name.to_string(),
            text,
            base64,
            media_type: None,
        },
    )
    .await
    .expect("stage the attachment");
    publish(
        &fx.ctx,
        PublishParams {
            message: format!("attach {name}"),
            changeset: handle,
            override_lint: false,
        },
    )
    .await
    .expect("publish");
}

/// Writes a tombstone for `a.files/gone.png`, as a purge leaves.
async fn seed_purged(fx: &Fixture) {
    let catalog = crate::attachments::ingest::catalog_row(&fx.test.app, fx.catalog_id().await)
        .await
        .expect("the catalog row");
    crate::attachments::ingest::ensure_ready(&fx.test.app, &catalog)
        .await
        .expect("ready");
    fixtures::seed_manifest(
        &fx.pool(),
        fx.catalog_id().await,
        "a.files/gone.png",
        &Manifest::Purged {
            media_type: "image/png".to_string(),
            purged: true,
            sha256: Digest::from_bytes([1; 32]),
            size: 3,
        },
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn concept_api_lists_attachments() {
    let fx = fixture(|_| {}).await;
    let key = reader(&fx).await;
    let bare = get(
        &fx,
        "/api/v1/catalogs/pg/concepts/a.md?full=true",
        Some(&key),
    )
    .await;
    publish_file(&fx, "notes.txt", b"hello\n").await;
    publish_file(&fx, "pic.png", PNG).await;
    seed_purged(&fx).await;

    let listed = get(
        &fx,
        "/api/v1/catalogs/pg/concepts/a.md?full=true",
        Some(&key),
    )
    .await;

    assert_eq!(bare.status, StatusCode::OK);
    let bare: serde_json::Value = serde_json::from_slice(&bare.body).unwrap();
    assert!(bare.get("attachments").is_none(), "{bare}");
    assert_eq!(listed.status, StatusCode::OK);
    let json: serde_json::Value = serde_json::from_slice(&listed.body).unwrap();
    let names: Vec<(&str, &str, bool)> = json["attachments"]
        .as_array()
        .expect("a list")
        .iter()
        .map(|file| {
            (
                file["path"].as_str().unwrap(),
                file["media_type"].as_str().unwrap(),
                file["purged"].as_bool().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        names,
        [
            ("/a.files/gone.png", "image/png", true),
            ("/a.files/notes.txt", "text/plain", false),
            ("/a.files/pic.png", "image/png", false),
        ]
    );
    assert_eq!(json["attachments"][1]["size"], 6);
    // The rendered body is still there beside the list.
    assert!(json["body_html"].is_string());
}

#[tokio::test(flavor = "multi_thread")]
async fn attachment_endpoint_redirects_per_mode() {
    let fx = fixture(|_| {}).await;
    let key = reader(&fx).await;
    publish_file(&fx, "pic.png", PNG).await;

    // The filesystem bucket proxies: the link is this server's download route.
    let proxied = get(
        &fx,
        "/api/v1/catalogs/pg/attachments/a.files/pic.png",
        Some(&key),
    )
    .await;
    assert_eq!(proxied.status, StatusCode::SEE_OTHER);
    let target = proxied
        .header("location")
        .strip_prefix("https://example.com")
        .expect("a link on the public url")
        .to_string();
    assert!(target.starts_with("/attachments/download/"), "{target}");
    // A link is a credential: never cached, never sent on as a referrer.
    assert_eq!(proxied.header("cache-control"), "no-store");
    assert_eq!(proxied.header("referrer-policy"), "no-referrer");
    // The link serves the bytes as a download, not as a page of this origin.
    let served = get(&fx, &target, None).await;
    assert_eq!(served.status, StatusCode::OK);
    assert_eq!(served.body, PNG);
    assert!(served
        .header("content-disposition")
        .starts_with("attachment"));
    assert_eq!(served.header("x-content-type-options"), "nosniff");

    // An S3 bucket in presign mode: a presigned bucket URL, no token of ours.
    fx.presigned_memory_bucket().await;
    let presigned = get(
        &fx,
        "/api/v1/catalogs/pg/attachments/a.files/pic.png",
        Some(&key),
    )
    .await;
    assert_eq!(presigned.status, StatusCode::SEE_OTHER);
    let location = presigned.header("location");
    assert!(
        location.starts_with(&format!(
            "https://memory.example.com/catalogs/{}/sha256/",
            fx.catalog_id().await
        )),
        "{location}"
    );
    assert!(!location.contains("/attachments/download/"), "{location}");
    assert_eq!(presigned.header("cache-control"), "no-store");
}

#[tokio::test(flavor = "multi_thread")]
async fn attachment_endpoint_checks_read_access() {
    let fx = fixture(|_| {}).await;
    let key = reader(&fx).await;
    publish_file(&fx, "pic.png", PNG).await;
    seed_purged(&fx).await;
    let uri = "/api/v1/catalogs/pg/attachments/a.files/pic.png";
    assert_eq!(
        get(&fx, uri, Some(&key)).await.status,
        StatusCode::SEE_OTHER
    );

    // No credential: the API's 401, and no link.
    let anonymous = get(&fx, uri, None).await;
    assert_eq!(anonymous.status, StatusCode::UNAUTHORIZED);
    assert_eq!(anonymous.header("location"), "");
    // A key that does not reach the catalog never learns it has the file.
    fx.test
        .catalog_on_new_store("store-b", "other", &[("o.md", "---\ntype: Note\n---\nx\n")])
        .await;
    let stranger = crate::mcp::testing::stored_secret_of(
        &fx.test,
        crate::db::TEST_USER,
        "stranger",
        Access::Read,
        &["other"],
        false,
    )
    .await;
    let unreached = get(&fx, uri, Some(&stranger)).await;
    assert_eq!(unreached.status, StatusCode::NOT_FOUND);
    assert_eq!(unreached.header("location"), "");
    // Missing, purged and not-an-attachment answers, each without a link.
    let missing = get(
        &fx,
        "/api/v1/catalogs/pg/attachments/a.files/none.png",
        Some(&key),
    )
    .await;
    let purged = get(
        &fx,
        "/api/v1/catalogs/pg/attachments/a.files/gone.png",
        Some(&key),
    )
    .await;
    let not_attachment = get(&fx, "/api/v1/catalogs/pg/attachments/a.md", Some(&key)).await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND);
    assert_eq!(purged.status, StatusCode::GONE);
    assert_eq!(not_attachment.status, StatusCode::BAD_REQUEST);
    for refused in [&missing, &purged, &not_attachment] {
        assert_eq!(refused.header("location"), "");
    }

    // The reader signs in with a session cookie. Access taken away after the
    // page loaded is refused on the next request, so an image that was shown
    // stops being served on reload, and no link is minted.
    let mut browser = Browser::session_for(&fx.test, crate::db::TEST_USER).await;
    let before = browser.send(&fx.test, "GET", uri, Payload::Empty).await;
    assert_eq!(before.status, StatusCode::SEE_OTHER);
    let pool = fx.test.app.accounts().executor();
    crate::invalidate::testing::applied(&fx.test.app, async {
        crate::store::ceiling::set_member_access(
            pool,
            "pg",
            crate::store::ceiling::MemberAccess::None,
            &crate::store::audit::AuditActor::cli(),
            chrono::Utc::now(),
        )
        .await
        .expect("take the team's access away");
    })
    .await;
    let revoked = browser.send(&fx.test, "GET", uri, Payload::Empty).await;
    assert!(
        revoked.status == StatusCode::NOT_FOUND || revoked.status == StatusCode::FORBIDDEN,
        "{}",
        revoked.status
    );
    assert!(revoked.headers.get("location").is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_suspended_catalog_is_refused_and_a_disabled_server_has_no_route() {
    let fx = fixture(|_| {}).await;
    let key = reader(&fx).await;
    publish_file(&fx, "pic.png", PNG).await;
    crate::mcp::testing::suspend_catalogs(&fx.test, &["pg"]).await;
    let suspended = get(
        &fx,
        "/api/v1/catalogs/pg/attachments/a.files/pic.png",
        Some(&key),
    )
    .await;
    assert_eq!(suspended.status, StatusCode::FORBIDDEN);
    assert_eq!(suspended.header("location"), "");

    // Without `[attachments]` the route answers like any missing file.
    let off = crate::http::api::testing::app().await;
    let keys = crate::http::api::testing::keys(&off).await;
    let (status, _) = crate::http::api::testing::send(
        &off,
        "GET",
        "/api/v1/catalogs/main/attachments/systems/alpha.files/x.png",
        Some(&keys.read),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}
