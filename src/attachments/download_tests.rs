//! Downloads (plan Task 10, issue #1378): `get_attachment`, the proxy route
//! `GET /attachments/download/{token}`, and the attachment list of
//! `get_concept`. The upload side is tested in `ingest_tests.rs` and
//! `crate::http::attachments_tests`.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{HeaderMap, Request, Response, StatusCode};
use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;

use crate::attachments::manifest::{Digest, Manifest};
use crate::attachments::store::AttachmentStore;
use crate::attachments::testing::{fixture, fixture_with, Fixture};
use crate::http::router;
use crate::mcp::attachments::{
    attach_inline, get_attachment, AttachInlineParams, AttachmentDownload, GetAttachmentParams,
};
use crate::mcp::changesets::{publish, PublishParams};
use crate::mcp::documents::{get_concept, GetConceptParams};
use crate::mcp::testing::open;

// The manifest fixtures are shared with the integration tests.
use crate::write_attachment_tests::fixtures;

/// The first bytes of a PNG file: sniffed as `image/png`, not as text.
const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR\x00\x00\x00\x01";

/// The scheme and host `enabled_config` gives `public_url`.
const ORIGIN: &str = "https://example.com";

/// Stages `bytes` as `name` of `a.md` in `handle`.
async fn stage(fx: &Fixture, handle: &str, name: &str, bytes: &[u8], media_type: Option<&str>) {
    let text = std::str::from_utf8(bytes).ok().map(str::to_string);
    let base64 = text.is_none().then(|| STANDARD.encode(bytes));
    attach_inline(
        &fx.ctx,
        AttachInlineParams {
            changeset: handle.to_string(),
            concept: "a.md".to_string(),
            filename: name.to_string(),
            text,
            base64,
            media_type: media_type.map(str::to_string),
        },
    )
    .await
    .expect("stage the attachment");
}

/// Stages `bytes` as `name` in a changeset of its own and publishes it.
async fn publish_file(fx: &Fixture, name: &str, bytes: &[u8], media_type: Option<&str>) {
    let handle = open(&fx.ctx).await;
    stage(fx, &handle, name, bytes, media_type).await;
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

fn params(path: &str) -> GetAttachmentParams {
    GetAttachmentParams {
        path: path.to_string(),
        catalog: None,
        revision: None,
        changeset: None,
        inline: false,
    }
}

async fn read(fx: &Fixture, params: GetAttachmentParams) -> AttachmentDownload {
    get_attachment(&fx.ctx, params)
        .await
        .expect("get_attachment answers")
}

/// What a download answered.
struct Fetched {
    status: StatusCode,
    headers: HeaderMap,
    body: Vec<u8>,
}

/// `GET`s `uri` (a path) through the whole router.
async fn fetch(fx: &Fixture, uri: &str) -> Fetched {
    let response = router(Arc::clone(&fx.test.app), &CancellationToken::new())
        .oneshot(
            Request::builder()
                .uri(uri)
                .body(Body::empty())
                .expect("a request"),
        )
        .await
        .expect("the router answers");
    let status = response.status();
    let headers = response.headers().clone();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the body")
        .to_vec();
    Fetched {
        status,
        headers,
        body,
    }
}

/// A proxy link's path.
fn path_of(link: &AttachmentDownload) -> &str {
    link.download_url
        .as_deref()
        .expect("a link")
        .strip_prefix(ORIGIN)
        .expect("a link on the public url")
}

fn header<'a>(fetched: &'a Fetched, name: &str) -> &'a str {
    fetched
        .headers
        .get(name)
        .unwrap_or_else(|| panic!("no {name} header"))
        .to_str()
        .expect("ascii")
}

/// Drops the owner team's access to `pg` to nothing, as an admin would.
async fn revoke_read(fx: &Fixture) {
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
}

#[tokio::test(flavor = "multi_thread")]
async fn proxy_mode_streams_with_safe_headers() {
    let fx = fixture(|_| {}).await;
    publish_file(&fx, "notes.txt", b"hello download\n", None).await;

    let link = read(&fx, params("/a.files/notes.txt")).await;
    let served = fetch(&fx, path_of(&link)).await;

    assert_eq!(served.status, StatusCode::OK);
    assert_eq!(served.body, b"hello download\n");
    assert_eq!(link.size, 15);
    assert_eq!(link.path, "/a.files/notes.txt");
    assert_eq!(header(&served, "content-length"), "15");
    assert_eq!(header(&served, "content-type"), "text/plain");
    assert_eq!(
        header(&served, "content-disposition"),
        "attachment; filename*=UTF-8''notes.txt"
    );
    assert_eq!(header(&served, "x-content-type-options"), "nosniff");
    assert_eq!(
        header(&served, "content-security-policy"),
        "default-src 'none'; sandbox"
    );
    assert_eq!(header(&served, "cache-control"), "private, no-store");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stored_html_file_is_served_as_an_inert_download() {
    let fx = fixture(|_| {}).await;
    let page = b"<html><script>alert(document.cookie)</script></html>";
    publish_file(&fx, "page.html", page, Some("text/html")).await;
    publish_file(
        &fx,
        "pic.svg",
        b"<svg onload=\"alert(1)\"/>",
        Some("image/svg+xml"),
    )
    .await;

    for name in ["page.html", "pic.svg"] {
        let link = read(&fx, params(&format!("a.files/{name}"))).await;
        let served = fetch(&fx, path_of(&link)).await;

        assert_eq!(served.status, StatusCode::OK, "{name}");
        // The type is the manifest's, but nothing may render it in our origin.
        assert!(
            header(&served, "content-disposition").starts_with("attachment;"),
            "{name}"
        );
        assert_eq!(
            header(&served, "x-content-type-options"),
            "nosniff",
            "{name}"
        );
        assert_eq!(
            header(&served, "content-security-policy"),
            "default-src 'none'; sandbox",
            "{name}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn filesystem_bucket_always_proxies() {
    let fx = fixture(|_| {}).await;
    publish_file(&fx, "notes.txt", b"hello\n", None).await;

    let link = read(&fx, params("a.files/notes.txt")).await;

    assert!(
        link.download_url
            .as_deref()
            .expect("a link")
            .starts_with("https://example.com/attachments/download/"),
        "{}",
        link.download_url.as_deref().expect("a link")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn presign_mode_returns_a_presigned_url() {
    let fx = fixture(|_| {}).await;
    let store = fx.presigned_memory_bucket().await;
    publish_file(&fx, "notes.txt", b"hello\n", None).await;

    let link = read(&fx, params("a.files/notes.txt")).await;

    let prefix = format!(
        "https://memory.example.com/catalogs/{}/sha256/",
        fx.catalog_id().await
    );
    assert!(
        link.download_url
            .as_deref()
            .expect("a link")
            .starts_with(&prefix),
        "{}",
        link.download_url.as_deref().expect("a link")
    );
    assert!(!link
        .download_url
        .as_deref()
        .expect("a link")
        .contains("/attachments/download/"));
    let expires =
        chrono::DateTime::parse_from_rfc3339(link.expires_at.as_deref().expect("an expiry"))
            .expect("a timestamp");
    let remaining = (expires.with_timezone(&chrono::Utc) - chrono::Utc::now()).num_seconds();
    assert!((295..=300).contains(&remaining), "{remaining}");
    // The bytes are in the bucket the URL points at, and the route was not involved.
    assert!(store
        .head(&object_of(&fx, &link).await)
        .await
        .unwrap()
        .is_some());
}

/// The content key of the attachment `link` describes.
async fn object_of(
    fx: &Fixture,
    link: &AttachmentDownload,
) -> crate::attachments::store::ObjectKey {
    crate::attachments::store::ObjectKey::blob(
        "",
        fx.catalog_id().await,
        &Digest::parse(&link.sha256).expect("a digest"),
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn lost_read_access_rejects_a_download_token() {
    let fx = fixture(|_| {}).await;
    publish_file(&fx, "notes.txt", b"hello\n", None).await;
    let link = read(&fx, params("a.files/notes.txt")).await;
    let before = fetch(&fx, path_of(&link)).await;
    assert_eq!(before.status, StatusCode::OK);

    revoke_read(&fx).await;
    let after = fetch(&fx, path_of(&link)).await;
    let garbage = fetch(&fx, "/attachments/download/not-a-token").await;

    assert_eq!(after.status, StatusCode::UNAUTHORIZED);
    assert!(!after.body.windows(5).any(|window| window == b"hello"));
    // Lost access and a bad token are indistinguishable.
    assert_eq!(after.body, garbage.body);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_suspended_teams_token_is_rejected() {
    let fx = fixture(|_| {}).await;
    publish_file(&fx, "notes.txt", b"hello\n", None).await;
    let link = read(&fx, params("a.files/notes.txt")).await;

    crate::mcp::testing::suspend_catalogs(&fx.test, &["pg"]).await;
    let served = fetch(&fx, path_of(&link)).await;

    assert_eq!(served.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test(flavor = "multi_thread")]
async fn presign_checks_access_at_mint() {
    let fx = fixture(|_| {}).await;
    fx.presigned_memory_bucket().await;
    publish_file(&fx, "notes.txt", b"hello\n", None).await;
    crate::mcp::testing::suspend_catalogs(&fx.test, &["pg"]).await;

    let refused = get_attachment(&fx.ctx, params("a.files/notes.txt")).await;

    // No URL for a user who cannot read the catalog.
    let error = refused.expect_err("no read access, no url");
    assert!(!error.to_string().contains("memory.example.com"), "{error}");
}

#[tokio::test(flavor = "multi_thread")]
async fn bad_download_tokens_get_one_401() {
    let fx = fixture(|_| {}).await;
    publish_file(&fx, "notes.txt", b"hello\n", None).await;
    let link = read(&fx, params("a.files/notes.txt")).await;
    let tampered = format!("{}x", path_of(&link));
    // An upload token is the wrong purpose for the download route.
    let upload = crate::mcp::attachments::attach(
        &fx.ctx,
        crate::mcp::attachments::AttachParams {
            changeset: fx.handle.clone(),
            concept: "a.md".to_string(),
            filename: "other.txt".to_string(),
            media_type: None,
        },
    )
    .await
    .expect("an upload link")
    .upload_url
    .replace("/upload/", "/download/")
    .replace(ORIGIN, "");

    let garbage = fetch(&fx, "/attachments/download/not-a-token").await;
    let tampered = fetch(&fx, &tampered).await;
    let wrong_purpose = fetch(&fx, &upload).await;

    for answer in [&garbage, &tampered, &wrong_purpose] {
        assert_eq!(answer.status, StatusCode::UNAUTHORIZED);
        assert_eq!(answer.body, garbage.body);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_revision_download_returns_the_old_bytes() {
    let fx = fixture(|_| {}).await;
    publish_file(&fx, "notes.txt", b"version one\n", None).await;
    publish_file(&fx, "notes.txt", b"version two\n", None).await;
    // Publish (plan Task 9) is what sets the flag a revision read requires;
    // until it does, flag what the attachment tools wrote.
    sqlx::query(
        "UPDATE catalog.revisions SET attachment_manifest = true WHERE path LIKE '%.files/%'",
    )
    .execute(&fx.pool())
    .await
    .expect("flag the manifests");

    let current = read(&fx, params("a.files/notes.txt")).await;
    let mut first = params("a.files/notes.txt");
    first.revision = Some(1);
    let old = read(&fx, first).await;

    assert_eq!(fetch(&fx, path_of(&current)).await.body, b"version two\n");
    assert_eq!(fetch(&fx, path_of(&old)).await.body, b"version one\n");
    let mut missing = params("a.files/notes.txt");
    missing.revision = Some(9);
    let error = get_attachment(&fx.ctx, missing).await.unwrap_err();
    assert_eq!(error.kind(), "NotFound");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_staged_attachment_is_downloadable_by_its_changesets_owner() {
    let fx = fixture(|_| {}).await;
    stage(&fx, &fx.handle, "draft.txt", b"not published yet\n", None).await;

    let published = get_attachment(&fx.ctx, params("a.files/draft.txt")).await;
    let mut through = params("a.files/draft.txt");
    through.changeset = Some(fx.handle.clone());
    let link = read(&fx, through).await;

    assert_eq!(published.unwrap_err().kind(), "NotFound");
    assert_eq!(
        fetch(&fx, path_of(&link)).await.body,
        b"not published yet\n"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn revision_and_changeset_together_are_refused() {
    let fx = fixture(|_| {}).await;
    let mut both = params("a.files/notes.txt");
    both.revision = Some(1);
    both.changeset = Some(fx.handle.clone());

    let error = get_attachment(&fx.ctx, both).await.unwrap_err();

    assert_eq!(error.kind(), "Refused");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_path_that_is_not_an_attachment_path_is_refused() {
    let fx = fixture(|_| {}).await;

    let error = get_attachment(&fx.ctx, params("/a.md")).await.unwrap_err();

    assert_eq!(error.kind(), "InvalidPath");
}

/// Marks the catalog ready for attachments, as the first attachment call does,
/// so a manifest written straight to the store is read as one.
async fn make_ready(fx: &Fixture) {
    let catalog = crate::attachments::ingest::catalog_row(&fx.test.app, fx.catalog_id().await)
        .await
        .expect("the catalog row");
    crate::attachments::ingest::ensure_ready(&fx.test.app, &catalog)
        .await
        .expect("ready");
}

/// A tombstone for the bytes `seed` names, written at `path`.
async fn seed_purged(fx: &Fixture, path: &str, seed: u8) {
    fixtures::seed_manifest(
        &fx.pool(),
        fx.catalog_id().await,
        path,
        &Manifest::Purged {
            media_type: "image/png".to_string(),
            purged: true,
            sha256: Digest::from_bytes([seed; 32]),
            size: 3,
        },
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn purged_is_410_and_tool_error() {
    let fx = fixture(|_| {}).await;
    make_ready(&fx).await;
    seed_purged(&fx, "a.files/gone.png", 1).await;

    let error = get_attachment(&fx.ctx, params("a.files/gone.png"))
        .await
        .unwrap_err();

    assert_eq!(error.kind(), "AttachmentPurged");
    assert_eq!(
        crate::http::AppError(error).status(),
        StatusCode::GONE,
        "the HTTP surfaces answer 410"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_proxy_token_for_a_replaced_incarnation_is_410() {
    let fx = fixture(|_| {}).await;
    publish_file(&fx, "notes.txt", b"secret-ish bytes\n", None).await;
    let link = read(&fx, params("a.files/notes.txt")).await;
    let digest = Digest::parse(&link.sha256).expect("a digest");
    assert_eq!(fetch(&fx, path_of(&link)).await.status, StatusCode::OK);

    // A purge deletes the blob row; the same bytes are then uploaded again,
    // which starts a new incarnation under the same digest.
    fixtures::drop_blob(&fx.pool(), fx.catalog_id().await, &digest).await;
    let handle = open(&fx.ctx).await;
    stage(&fx, &handle, "again.txt", b"secret-ish bytes\n", None).await;
    let served = fetch(&fx, path_of(&link)).await;

    assert_eq!(served.status, StatusCode::GONE);
    assert!(
        !String::from_utf8_lossy(&served.body).contains("secret-ish"),
        "the new incarnation's bytes must not be served"
    );
    // The tool agrees: the old manifest is a stale copy of purged bytes.
    let error = get_attachment(&fx.ctx, params("a.files/notes.txt"))
        .await
        .unwrap_err();
    assert_eq!(error.kind(), "AttachmentPurged");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_missing_object_is_404() {
    let fx = fixture(|_| {}).await;
    publish_file(&fx, "notes.txt", b"hello\n", None).await;
    let link = read(&fx, params("a.files/notes.txt")).await;
    fn remove_files(dir: &std::path::Path) {
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                remove_files(&path);
            } else {
                std::fs::remove_file(&path).expect("remove an object");
            }
        }
    }
    remove_files(&fx.dir.path().join("bucket"));

    let served = fetch(&fx, path_of(&link)).await;

    assert_eq!(served.status, StatusCode::NOT_FOUND);
}

#[tokio::test(flavor = "multi_thread")]
async fn get_attachment_refuses_in_a_catalog_that_is_not_ready() {
    let fx = fixture_with(&[("a.files/legacy.txt", "ordinary")], |_| {}).await;

    let error = get_attachment(&fx.ctx, params("a.files/x.txt"))
        .await
        .unwrap_err();

    assert_eq!(error.kind(), "Refused");
    assert!(error.to_string().contains("a.files/legacy.txt"), "{error}");
}

#[tokio::test(flavor = "multi_thread")]
async fn inline_returns_text_and_refuses_binary() {
    let fx = fixture(|_| {}).await;
    publish_file(&fx, "notes.txt", b"just text\n", None).await;
    publish_file(&fx, "pic.png", PNG, None).await;
    let mut inline = params("a.files/notes.txt");
    inline.inline = true;
    let mut binary = params("a.files/pic.png");
    binary.inline = true;

    let text = read(&fx, inline).await;
    let refused = get_attachment(&fx.ctx, binary).await.unwrap_err();

    assert_eq!(text.text.as_deref(), Some("just text\n"));
    assert_eq!(refused.kind(), "Refused");
    assert!(refused.to_string().contains("download_url"), "{refused}");
    // Without `inline` there is no text field at all.
    let plain = read(&fx, params("a.files/notes.txt")).await;
    assert!(plain.text.is_none());
    assert!(!serde_json::to_string(&plain).unwrap().contains("\"text\""));
}

#[tokio::test(flavor = "multi_thread")]
async fn inline_refuses_a_file_over_the_inline_limit() {
    let fx = fixture(|config| config.attachments.inline_max = bytesize::ByteSize::b(8)).await;
    make_ready(&fx).await;
    // `attach_inline` is capped by the same limit, so write the manifest directly.
    fixtures::seed_manifest(
        &fx.pool(),
        fx.catalog_id().await,
        "a.files/big.txt",
        &Manifest::Live {
            incarnation: uuid::Uuid::new_v4(),
            media_type: "text/plain".to_string(),
            sha256: Digest::from_bytes([7; 32]),
            size: 100,
            uploaded_by: "alice".to_string(),
        },
    )
    .await;
    let mut inline = params("a.files/big.txt");
    inline.inline = true;

    let error = get_attachment(&fx.ctx, inline).await.unwrap_err();

    assert_eq!(error.kind(), "Refused");
    assert!(error.to_string().contains("inline"), "{error}");
}

fn concept_params(changeset: Option<&str>) -> GetConceptParams {
    GetConceptParams {
        path: "a.md".to_string(),
        catalog: None,
        links: false,
        raw: false,
        section: None,
        full: false,
        changeset: changeset.map(str::to_string),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn get_concept_lists_attachments() {
    let fx = fixture(|_| {}).await;
    let bare = get_concept(&fx.ctx, concept_params(None)).await.unwrap();
    publish_file(&fx, "notes.txt", b"hello\n", None).await;
    publish_file(&fx, "pic.png", PNG, None).await;
    seed_purged(&fx, "a.files/gone.png", 1).await;
    let staged = open(&fx.ctx).await;
    stage(&fx, &staged, "draft.txt", b"draft\n", None).await;

    let published = get_concept(&fx.ctx, concept_params(None)).await.unwrap();
    let drafts = get_concept(&fx.ctx, concept_params(Some(&staged)))
        .await
        .unwrap();

    assert!(bare.attachments.is_empty());
    assert!(
        !serde_json::to_string(&bare)
            .unwrap()
            .contains("attachments"),
        "an empty list is left out"
    );
    let listed: Vec<(&str, u64, &str, bool)> = published
        .attachments
        .iter()
        .map(|file| {
            (
                file.path.as_str(),
                file.size,
                file.media_type.as_str(),
                file.purged,
            )
        })
        .collect();
    assert_eq!(
        listed,
        [
            ("/a.files/gone.png", 3, "image/png", true),
            ("/a.files/notes.txt", 6, "text/plain", false),
            (
                "/a.files/pic.png",
                u64::try_from(PNG.len()).unwrap(),
                "image/png",
                false
            ),
        ]
    );
    // No URL, token or digest: only what a listing needs.
    let json = serde_json::to_string(&published.attachments).unwrap();
    assert!(!json.contains("http") && !json.contains("sha256"), "{json}");
    // The overlay shows the staged file too.
    assert_eq!(drafts.attachments.len(), 4);
    assert!(drafts
        .attachments
        .iter()
        .any(|file| file.path == "/a.files/draft.txt"));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unreachable_bucket_is_unavailable_and_concepts_still_read() {
    let fx = fixture(|_| {}).await;
    publish_file(&fx, "notes.txt", b"hello\n", None).await;
    fx.lose_the_bucket().await;

    let error = get_attachment(&fx.ctx, params("a.files/notes.txt"))
        .await
        .unwrap_err();
    let concept = get_concept(&fx.ctx, concept_params(None)).await.unwrap();

    assert_eq!(error.kind(), "AttachmentsUnavailable");
    assert_eq!(concept.attachments.len(), 1);
}

/// A file of four filesystem chunks (the upload cap is 256 KiB).
const BIG: usize = 250_000;

/// A download answered but not yet read, and the slot it holds.
///
/// The file is 250,000 bytes, four 64 KiB chunks, more than the two chunks the body buffers, so the
/// transfer cannot finish until the client reads.
async fn unread_download(fx: &Fixture) -> (Response<Body>, String) {
    publish_file(fx, "big.bin", &vec![7u8; BIG], None).await;
    let link = read(fx, params("a.files/big.bin")).await;
    let uri = path_of(&link).to_string();
    let response = router(Arc::clone(&fx.test.app), &CancellationToken::new())
        .oneshot(
            Request::builder()
                .uri(&uri)
                .body(Body::empty())
                .expect("a request"),
        )
        .await
        .expect("the router answers");
    assert_eq!(response.status(), StatusCode::OK);
    (response, uri)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_download_holds_its_transfer_slot_until_the_body_ends() {
    let fx = fixture(|config| config.attachments.max_concurrent_transfers = 1).await;
    let transfers = Arc::clone(fx.test.app.transfers());
    let (response, uri) = unread_download(&fx).await;

    // The body has not been read: the slot is still taken.
    let busy = fetch(&fx, &uri).await;
    let held = transfers.available_permits();
    drop(response);
    // The task sees the dropped body on its next send and ends.
    timeout_permits(&transfers, 1).await;

    assert_eq!(busy.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(held, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_client_that_stops_reading_loses_its_slot_at_the_deadline() {
    let fx = fixture(|config| {
        config.attachments.max_concurrent_transfers = 1;
        config.attachments.transfer_timeout = std::time::Duration::from_millis(300);
    })
    .await;
    let transfers = Arc::clone(fx.test.app.transfers());
    let (response, uri) = unread_download(&fx).await;
    assert_eq!(transfers.available_permits(), 0);

    // The response is kept and never read: only the deadline can free the slot.
    timeout_permits(&transfers, 1).await;
    let next = fetch(&fx, &uri).await;

    assert_eq!(next.status, StatusCode::OK);
    assert_eq!(next.body.len(), BIG);
    drop(response);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stuck_blob_read_answers_503_at_the_deadline_and_frees_the_slot() {
    let fx = fixture(|config| {
        config.attachments.max_concurrent_transfers = 1;
        config.attachments.transfer_timeout = std::time::Duration::from_millis(300);
    })
    .await;
    publish_file(&fx, "notes.txt", b"hello\n", None).await;
    let link = read(&fx, params("a.files/notes.txt")).await;
    let transfers = Arc::clone(fx.test.app.transfers());
    // Another connection holds the blob table, so the incarnation read waits.
    let pool = fx.pool();
    let mut blocker = pool.begin().await.expect("a transaction");
    sqlx::query("LOCK TABLE catalog.attachment_blobs IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *blocker)
        .await
        .expect("the lock");

    let started = std::time::Instant::now();
    let stuck = fetch(&fx, path_of(&link)).await;
    let waited = started.elapsed();
    // Read while the blocker is still held.
    let free = transfers.available_permits();
    blocker.rollback().await.expect("released");

    assert_eq!(stuck.status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(waited < std::time::Duration::from_secs(3), "{waited:?}");
    assert_eq!(free, 1);
    assert_eq!(fetch(&fx, path_of(&link)).await.status, StatusCode::OK);
}

#[tokio::test(flavor = "multi_thread")]
async fn without_a_public_url_inline_still_returns_the_text_and_a_plain_read_names_the_fix() {
    let fx = fixture(|config| config.public_url = None).await;
    publish_file(&fx, "notes.txt", b"just text\n", None).await;
    let mut inline = params("a.files/notes.txt");
    inline.inline = true;

    let text = read(&fx, inline).await;
    let plain = get_attachment(&fx.ctx, params("a.files/notes.txt"))
        .await
        .unwrap_err();

    assert_eq!(text.text.as_deref(), Some("just text\n"));
    assert!(text.download_url.is_none() && text.expires_at.is_none());
    let json = serde_json::to_string(&text).unwrap();
    assert!(!json.contains("download_url") && !json.contains("expires_at"));
    assert_eq!(plain.kind(), "Refused");
    let message = plain.to_string();
    assert!(message.contains("configure `public_url`"), "{message}");
    assert!(!message.contains("use `inline`"), "{message}");
}

/// Waits up to five seconds for `transfers` to have `want` free slots.
async fn timeout_permits(transfers: &tokio::sync::Semaphore, want: usize) {
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while transfers.available_permits() != want {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the slot is freed");
}

#[tokio::test(flavor = "multi_thread")]
async fn get_concept_ignores_files_folders_in_a_catalog_that_is_not_ready() {
    let fx = fixture_with(&[("a.files/legacy.txt", "ordinary")], |_| {}).await;

    let concept = get_concept(&fx.ctx, concept_params(None)).await.unwrap();

    assert!(concept.attachments.is_empty());
}

#[test]
fn a_prefix_range_ends_at_the_next_character() {
    use crate::store::documents::prefix_upper_bound;

    assert_eq!(prefix_upper_bound("a.files/").as_deref(), Some("a.files0"));
    assert_eq!(prefix_upper_bound("a%_/").as_deref(), Some("a%_0"));
    // A last character with no successor is dropped and the one before steps.
    assert_eq!(
        prefix_upper_bound(&format!("ab{}", char::MAX)).as_deref(),
        Some("ac")
    );
    // The surrogate gap is skipped.
    assert_eq!(prefix_upper_bound("\u{d7ff}").as_deref(), Some("\u{e000}"));
    assert_eq!(prefix_upper_bound(&char::MAX.to_string()), None);
    assert_eq!(prefix_upper_bound(""), None);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_folder_read_is_a_literal_byte_range() {
    let fx = fixture(|_| {}).await;
    let catalog_id = fx.catalog_id().await;
    // `%` and `_` are literal, and a sibling folder that merely sorts nearby
    // (`a.files-x`, `a.filesx`) is outside the range.
    for path in [
        "a%.files/x",
        "a_.files/x",
        "a.files/x",
        "a.files-x/x",
        "a.filesx",
    ] {
        seed_purged(&fx, path, 1).await;
    }

    let found = crate::store::documents::attachments_under(&fx.pool(), catalog_id, "a%.files/")
        .await
        .expect("reads");

    let paths: Vec<_> = found.iter().map(|(path, _)| path.as_str()).collect();
    assert_eq!(paths, ["a%.files/x"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_folder_read_uses_the_byte_order_index() {
    let fx = fixture(|_| {}).await;
    let mut tx = fx.pool().begin().await.expect("a transaction");
    // A table this small is read by a sequential scan whatever the indexes
    // offer, so the planner is told not to: what is asked is whether the
    // index can serve the query.
    sqlx::query("SET LOCAL enable_seqscan = off")
        .execute(&mut *tx)
        .await
        .expect("set");

    let plan: Vec<String> =
        // `AssertSqlSafe`: the text is a constant of ours, not input.
        sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "EXPLAIN {}",
            crate::store::documents::ATTACHMENTS_UNDER_SQL
        )))
        .bind(fx.catalog_id().await)
        .bind("a.files/")
        .bind("a.files0")
        .fetch_all(&mut *tx)
        .await
        .expect("explains");

    let plan = plan.join("\n");
    assert!(plan.contains("documents_live_path_bytes"), "{plan}");
    assert!(!plan.contains("Sort"), "{plan}");
}
