//! The upload route (plan Task 8, issue #1376): `PUT /attachments/upload/{token}`.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use bytes::Bytes;
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;

use crate::attachments::testing::{fixture, Fixture};
use crate::http::router;
use crate::mcp::attachments::{attach, AttachParams};

/// A `PUT` outcome: status, `Retry-After`, and the JSON body.
struct Reply {
    status: StatusCode,
    retry_after: Option<String>,
    json: serde_json::Value,
}

/// The upload URL's path for a link `attach` minted for `name`.
async fn link(fx: &Fixture, name: &str) -> String {
    let link = attach(
        &fx.ctx,
        AttachParams {
            changeset: fx.handle.clone(),
            concept: "a.md".to_string(),
            filename: name.to_string(),
            media_type: None,
        },
    )
    .await
    .expect("mint a link");
    link.upload_url
        .trim_start_matches("https://example.com")
        .to_string()
}

/// `PUT`s `body` to `uri` through the whole router.
async fn put(fx: &Fixture, uri: &str, body: Body, length: Option<u64>) -> Reply {
    let mut request = Request::builder().method("PUT").uri(uri);
    if let Some(length) = length {
        request = request.header("content-length", length);
    }
    let response = router(Arc::clone(&fx.test.app), &CancellationToken::new())
        .oneshot(request.body(body).expect("a request"))
        .await
        .expect("the router answers");
    let status = response.status();
    let retry_after = response
        .headers()
        .get("retry-after")
        .map(|value| value.to_str().unwrap().to_string());
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    Reply {
        status,
        retry_after,
        json: serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null),
    }
}

async fn put_bytes(fx: &Fixture, uri: &str, bytes: &[u8]) -> Reply {
    put(fx, uri, Body::from(bytes.to_vec()), None).await
}

#[tokio::test(flavor = "multi_thread")]
async fn a_valid_token_stages_the_upload() {
    let fx = fixture(|_| {}).await;
    let uri = link(&fx, "notes.txt").await;

    let reply = put_bytes(&fx, &uri, b"hello over http\n").await;

    assert_eq!(reply.status, StatusCode::CREATED, "{}", reply.json);
    assert_eq!(reply.json["path"], "a.files/notes.txt");
    assert_eq!(reply.json["size"], 16);
    assert_eq!(fx.count("attachment_blobs").await, 1);
    assert_eq!(fx.count("attachment_uploads").await, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn bad_tokens_get_one_401() {
    let fx = fixture(|_| {}).await;
    let uri = link(&fx, "notes.txt").await;
    let tampered = format!("{}x", uri);

    let garbage = put_bytes(&fx, "/attachments/upload/not-a-token", b"x").await;
    let tampered = put_bytes(&fx, &tampered, b"x").await;

    assert_eq!(garbage.status, StatusCode::UNAUTHORIZED);
    assert_eq!(tampered.status, StatusCode::UNAUTHORIZED);
    assert_eq!(garbage.json, tampered.json);
    assert_eq!(fx.count("attachment_uploads").await, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn declared_oversize_is_413_without_reading() {
    let fx = fixture(|config| config.attachments.max_file_size = bytesize::ByteSize::b(100)).await;
    let uri = link(&fx, "big.txt").await;
    let polled = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&polled);
    let body = Body::from_stream(futures_util::stream::once(async move {
        flag.store(true, Ordering::SeqCst);
        Ok::<_, std::io::Error>(Bytes::from_static(b"x"))
    }));

    let reply = put(&fx, &uri, body, Some(101)).await;

    assert_eq!(reply.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert!(!polled.load(Ordering::SeqCst), "the body was read");
    assert_eq!(fx.count("attachment_uploads").await, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn streamed_oversize_is_413_and_leaves_nothing() {
    let fx = fixture(|config| config.attachments.max_file_size = bytesize::ByteSize::b(100)).await;
    let uri = link(&fx, "big.txt").await;

    let reply = put_bytes(&fx, &uri, &[b'x'; 300]).await;

    assert_eq!(reply.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(fx.count("attachment_blobs").await, 0);
    assert_eq!(fx.count("attachment_uploads").await, 0);
    assert_eq!(fx.objects(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn quota_over_http_is_413() {
    let fx = fixture(|config| config.attachments.default_catalog_quota = bytesize::ByteSize::b(10))
        .await;
    let uri = link(&fx, "big.txt").await;

    let reply = put_bytes(&fx, &uri, b"more than ten bytes").await;

    assert_eq!(reply.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(fx.objects(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_secret_in_a_text_upload_is_400() {
    let fx = fixture(|_| {}).await;
    let uri = link(&fx, "key.txt").await;
    let key = "-----BEGIN RSA PRIVATE KEY-----\nMIIEowIBAAKCAQEAxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx\n-----END RSA PRIVATE KEY-----\n";

    let reply = put_bytes(&fx, &uri, key.as_bytes()).await;

    assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{}", reply.json);
    assert_eq!(fx.objects(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn lost_write_access_rejects_a_valid_token() {
    let fx = fixture(|_| {}).await;
    let uri = link(&fx, "notes.txt").await;
    crate::mcp::testing::suspend_catalogs(&fx.test, &["pg"]).await;

    let reply = put_bytes(&fx, &uri, b"hello").await;

    assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "{}", reply.json);
    assert_eq!(fx.count("attachment_uploads").await, 0);
    assert_eq!(fx.objects(), 0);
}

/// A user whose team access to the catalog drops to read-only (not
/// suspended): a token minted while it could write is refused, which only the
/// write-level re-check can do.
#[tokio::test(flavor = "multi_thread")]
async fn a_user_who_can_only_read_is_refused_a_valid_token() {
    let fx = fixture(|_| {}).await;
    let uri = link(&fx, "notes.txt").await;
    let pool = fx.test.app.accounts().executor();
    crate::invalidate::testing::applied(&fx.test.app, async {
        crate::store::ceiling::set_member_access(
            pool,
            "pg",
            crate::store::ceiling::MemberAccess::Read,
            &crate::store::audit::AuditActor::cli(),
            chrono::Utc::now(),
        )
        .await
        .expect("make the catalog read-only for its team");
    })
    .await;

    let reply = put_bytes(&fx, &uri, b"hello").await;

    assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "{}", reply.json);
    assert_eq!(fx.count("attachment_uploads").await, 0);
    assert_eq!(fx.objects(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn closed_changeset_is_409() {
    let fx = fixture(|_| {}).await;
    let uri = link(&fx, "notes.txt").await;
    crate::mcp::changesets::discard(
        &fx.ctx,
        crate::mcp::changesets::DiscardParams {
            paths: None,
            changeset: fx.handle.clone(),
        },
    )
    .await
    .expect("discard the changeset");

    let reply = put_bytes(&fx, &uri, b"hello").await;

    assert_eq!(reply.status, StatusCode::CONFLICT, "{}", reply.json);
    assert_eq!(fx.objects(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn transfer_cap_answers_503() {
    let fx = fixture(|config| config.attachments.max_concurrent_transfers = 1).await;
    let uri = link(&fx, "notes.txt").await;
    let held = Arc::clone(fx.test.app.transfers())
        .try_acquire_owned()
        .expect("the one slot");

    let busy = put_bytes(&fx, &uri, b"hello").await;
    drop(held);
    let free = put_bytes(&fx, &uri, b"hello").await;

    assert_eq!(busy.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(busy.retry_after.as_deref(), Some("5"));
    assert_eq!(free.status, StatusCode::CREATED, "{}", free.json);
}

#[test]
fn a_database_outage_keeps_its_status_and_a_vanished_catalog_is_the_one_401() {
    use crate::error::OkfError;

    let outage =
        crate::http::attachments::catalog_refusal(OkfError::from(sqlx::Error::PoolTimedOut));
    let gone = crate::http::attachments::catalog_refusal(OkfError::Refused {
        reason: "the catalog no longer exists".to_string(),
    });

    assert!(
        [
            StatusCode::SERVICE_UNAVAILABLE,
            StatusCode::INTERNAL_SERVER_ERROR
        ]
        .contains(&outage.status()),
        "{}",
        outage.status()
    );
    assert_eq!(gone.status(), StatusCode::UNAUTHORIZED);
}

/// A body that sends one chunk and then never finishes.
fn stalled_body() -> Body {
    use futures_util::StreamExt;
    Body::from_stream(
        futures_util::stream::once(async { Ok::<_, std::io::Error>(Bytes::from_static(b"start")) })
            .chain(futures_util::stream::pending()),
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stalled_upload_times_out_frees_its_slot_and_commits_nothing() {
    let fx = fixture(|config| {
        config.attachments.max_concurrent_transfers = 1;
        config.attachments.transfer_timeout = std::time::Duration::from_millis(300);
    })
    .await;
    let uri = link(&fx, "notes.txt").await;
    let before = fx.entries().await;

    let stalled = put(&fx, &uri, stalled_body(), None).await;

    assert_eq!(
        stalled.status,
        StatusCode::SERVICE_UNAVAILABLE,
        "{}",
        stalled.json
    );
    assert_eq!(stalled.retry_after.as_deref(), Some("5"));
    assert_eq!(fx.count("attachment_blobs").await, 0);
    assert_eq!(fx.count("attachment_text").await, 0);
    assert_eq!(fx.entries().await, before, "a manifest was staged");
    assert_eq!(fx.test.app.transfers().available_permits(), 1);

    // The sweep owns the abandoned intent and temporary copy, so the retry
    // here only has to show the slot is free and the link still works.
    let retry = put_bytes(&fx, &uri, b"hello again\n").await;
    assert_eq!(retry.status, StatusCode::CREATED, "{}", retry.json);
    assert_eq!(fx.count("attachment_blobs").await, 1);
}
