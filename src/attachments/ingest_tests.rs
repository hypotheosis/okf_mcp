//! Ingest, the `attach` tools and the P4 transaction (plan Task 8, issue
//! #1376). The upload route's own tests are in `crate::http::attachments_tests`.

use bytes::Bytes;
use futures_util::StreamExt;

use crate::attachments::ingest::{self, open_source, Source};
use crate::attachments::manifest::{AttachmentName, AttachmentPath, Manifest};
use crate::attachments::testing::{fixture, high_vocabulary_text, Fixture};
use crate::error::OkfError;
use crate::mcp::attachments::{attach, attach_inline, AttachInlineParams, AttachParams};

/// `pg`'s concept the tests attach to, and a name under it.
const CONCEPT: &str = "a.md";

fn path(name: &str) -> AttachmentPath {
    AttachmentPath::new(CONCEPT, AttachmentName::new(name).unwrap()).unwrap()
}

/// Stages `bytes` as `name` through the ingest pipeline.
async fn stage(
    fx: &Fixture,
    name: &str,
    bytes: &[u8],
    declared: Option<&str>,
) -> Result<ingest::StagedAttachment, OkfError> {
    let pinned = fx
        .ctx
        .changeset(&fx.handle, crate::store::keys::Access::Write)
        .await?;
    ingest::stage(
        &fx.ctx,
        &pinned,
        &path(name),
        Source::Bytes(Bytes::copy_from_slice(bytes)),
        declared,
        None,
    )
    .await
}

/// The manifest staged at `a.files/<name>`, if any.
async fn manifest(fx: &Fixture, name: &str) -> Option<Manifest> {
    let want = format!("a.files/{name}");
    fx.entries()
        .await
        .into_iter()
        .find(|(path, _)| path.trim_start_matches('/') == want)
        .and_then(|(_, content)| content)
        .map(|bytes| serde_json::from_slice(&bytes).expect("a manifest"))
}

fn inline(
    fx: &Fixture,
    name: &str,
    text: Option<&str>,
    base64: Option<&str>,
) -> AttachInlineParams {
    AttachInlineParams {
        changeset: fx.handle.clone(),
        concept: CONCEPT.to_string(),
        filename: name.to_string(),
        text: text.map(str::to_string),
        base64: base64.map(str::to_string),
        media_type: None,
    }
}

fn live_incarnation(manifest: &Manifest) -> uuid::Uuid {
    match manifest {
        Manifest::Live { incarnation, .. } => *incarnation,
        Manifest::Purged { .. } => panic!("a purged manifest"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn upload_stages_a_manifest_and_a_blob() {
    let fx = fixture(|_| {}).await;

    let staged = stage(&fx, "notes.txt", b"hello attachments\n", None)
        .await
        .unwrap();

    assert_eq!(staged.path, "a.files/notes.txt");
    assert_eq!(staged.size, 18);
    let Some(Manifest::Live {
        media_type,
        sha256,
        size,
        ..
    }) = manifest(&fx, "notes.txt").await
    else {
        panic!("a live manifest is staged");
    };
    assert_eq!(
        (media_type.as_str(), sha256, size),
        ("text/plain", staged.sha256, 18)
    );
    assert_eq!(fx.count("attachment_blobs").await, 1);
    assert_eq!(fx.count("attachment_text").await, 1);
    // The intent row and the temporary object are gone after the commit.
    assert_eq!(fx.count("attachment_uploads").await, 0);
    assert_eq!(fx.objects(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn duplicate_uploads_share_the_incarnation() {
    let fx = fixture(|_| {}).await;

    stage(&fx, "one.txt", b"same bytes", None).await.unwrap();
    stage(&fx, "two.txt", b"same bytes", None).await.unwrap();
    // The same bytes again from a second changeset of the same user.
    let other = crate::mcp::testing::open(&fx.ctx).await;
    let pinned = fx
        .ctx
        .changeset(&other, crate::store::keys::Access::Write)
        .await
        .unwrap();
    ingest::stage(
        &fx.ctx,
        &pinned,
        &path("three.txt"),
        Source::Bytes(Bytes::from_static(b"same bytes")),
        None,
        None,
    )
    .await
    .unwrap();

    let one = live_incarnation(&manifest(&fx, "one.txt").await.unwrap());
    let two = live_incarnation(&manifest(&fx, "two.txt").await.unwrap());
    assert_eq!(one, two);
    let third: Vec<u8> = sqlx::query_scalar(
        "SELECT e.content FROM changeset_entries e JOIN changesets c ON c.id = e.changeset_id \
         WHERE c.handle = $1 AND e.path LIKE '%three.txt'",
    )
    .bind(&other)
    .fetch_one(&fx.pool())
    .await
    .unwrap();
    let third: Manifest = serde_json::from_slice(&third).unwrap();
    assert_eq!(live_incarnation(&third), one);
    assert_eq!(fx.count("attachment_blobs").await, 1);
    assert_eq!(fx.objects(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn same_bytes_twice_store_one_blob() {
    let fx = fixture(|_| {}).await;

    stage(&fx, "one.bin", &[0u8, 1, 2, 3], None).await.unwrap();
    stage(&fx, "one.bin", &[0u8, 1, 2, 3], None).await.unwrap();

    assert_eq!(fx.count("attachment_blobs").await, 1);
    assert_eq!(fx.count("attachment_text").await, 0);
    assert_eq!(fx.objects(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn upload_keeps_the_declared_media_type_and_captures_by_the_sniffed_one() {
    let fx = fixture(|_| {}).await;
    let png = [
        0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0, 0, 0, 0x0d,
    ];

    stage(&fx, "pic.txt", &png, Some("text/plain"))
        .await
        .unwrap();
    stage(
        &fx,
        "words.bin",
        b"plain words",
        Some("application/octet-stream"),
    )
    .await
    .unwrap();

    let Some(Manifest::Live { media_type, .. }) = manifest(&fx, "pic.txt").await else {
        panic!()
    };
    assert_eq!(media_type, "text/plain");
    let Some(Manifest::Live { media_type, .. }) = manifest(&fx, "words.bin").await else {
        panic!()
    };
    assert_eq!(media_type, "application/octet-stream");
    // Only the text-sniffed file is captured, whatever the client declared.
    assert_eq!(fx.count("attachment_text").await, 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn binary_attachments_are_not_captured() {
    let fx = fixture(|_| {}).await;

    stage(&fx, "blob.bin", &[0u8, 159, 146, 150, 0, 1], None)
        .await
        .unwrap();

    assert_eq!(fx.count("attachment_blobs").await, 1);
    assert_eq!(fx.count("attachment_text").await, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn quota_exceeded_leaves_nothing() {
    let fx = fixture(|config| config.attachments.default_catalog_quota = bytesize::ByteSize::b(10))
        .await;

    let error = stage(&fx, "big.txt", b"more than ten bytes", None)
        .await
        .unwrap_err();

    assert_eq!(error.kind(), "AttachmentQuotaExceeded");
    assert_eq!(fx.count("attachment_blobs").await, 0);
    assert_eq!(fx.count("attachment_uploads").await, 0);
    assert_eq!(fx.objects(), 0);
    assert!(manifest(&fx, "big.txt").await.is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn streamed_oversize_is_413_and_leaves_nothing() {
    let fx = fixture(|config| config.attachments.max_file_size = bytesize::ByteSize::b(100)).await;
    let chunks: Vec<Result<Bytes, std::io::Error>> =
        (0..3).map(|_| Ok(Bytes::from(vec![b'x'; 50]))).collect();
    let body: crate::attachments::store::BodyStream = Box::pin(futures_util::stream::iter(chunks));
    let pinned = fx
        .ctx
        .changeset(&fx.handle, crate::store::keys::Access::Write)
        .await
        .unwrap();

    let error = ingest::stage(
        &fx.ctx,
        &pinned,
        &path("big.txt"),
        Source::Stream(body, 100),
        None,
        None,
    )
    .await
    .unwrap_err();

    assert_eq!(error.kind(), "AttachmentTooLarge");
    assert_eq!(fx.count("attachment_blobs").await, 0);
    assert_eq!(fx.count("attachment_uploads").await, 0);
    assert_eq!(fx.objects(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_secret_in_a_text_attachment_is_refused() {
    let fx = fixture(|_| {}).await;
    let key = "-----BEGIN RSA PRIVATE KEY-----\nMIIEowIBAAKCAQEAxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx\n-----END RSA PRIVATE KEY-----\n";

    let error = stage(&fx, "key.txt", key.as_bytes(), None)
        .await
        .unwrap_err();

    assert_eq!(error.kind(), "SecretDetected");
    assert_eq!(fx.count("attachment_blobs").await, 0);
    assert_eq!(fx.count("attachment_uploads").await, 0);
    assert_eq!(fx.objects(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn prepare_streams_a_file_source() {
    use sha2::{Digest as _, Sha256};
    use std::io::Write;
    let block: Vec<u8> = (0..65_536u32).map(|n| (n % 251) as u8).collect();
    let mut hasher = Sha256::new();
    let mut files = Vec::new();
    for _ in 0..2 {
        let mut file = tempfile::tempfile().unwrap();
        for _ in 0..320 {
            file.write_all(&block).unwrap();
        }
        // Rewind: a file handed to `Source::File` is read from its start.
        std::io::Seek::rewind(&mut file).unwrap();
        files.push(file);
    }
    for _ in 0..320 {
        hasher.update(&block);
    }
    let size = 320 * block.len() as u64;
    assert_eq!(size, 20 * 1024 * 1024);

    // `prepare` itself: the digest and size match what was written.
    let fx = fixture(|_| {}).await;
    let app = &fx.test.app;
    let catalog = ingest::catalog_row(app, fx.catalog_id().await)
        .await
        .unwrap();
    ingest::ensure_ready(app, &catalog).await.unwrap();
    let target = ingest::Target {
        changeset_id: None,
        path: "a.files/big.bin",
    };
    let prepared = ingest::prepare(
        app,
        &catalog,
        Source::File(files.pop().unwrap(), size),
        &target,
    )
    .await
    .unwrap();
    assert_eq!(prepared.size, size);
    assert_eq!(
        prepared.sha256.as_bytes().as_slice(),
        hasher.clone().finalize().as_slice()
    );

    let file = files.pop().unwrap();
    let (mut body, cap) = open_source(Source::File(file, size), u64::MAX).unwrap();
    let mut seen = Sha256::new();
    let (mut chunks, mut largest, mut total) = (0usize, 0usize, 0u64);
    while let Some(chunk) = body.next().await {
        let chunk = chunk.unwrap();
        chunks += 1;
        largest = largest.max(chunk.len());
        total += chunk.len() as u64;
        seen.update(&chunk);
    }

    assert_eq!(cap, size);
    assert_eq!(total, size);
    assert_eq!(seen.finalize(), hasher.finalize());
    // Streamed in pieces of at most 1 MiB, never read whole.
    assert!(largest <= 1 << 20, "{largest}");
    assert!(chunks >= 20, "{chunks}");
}

#[tokio::test(flavor = "multi_thread")]
async fn attach_refuses_nested_files_names() {
    let fx = fixture(|_| {}).await;

    let nested = attach(
        &fx.ctx,
        AttachParams {
            changeset: fx.handle.clone(),
            concept: "a.files/b.md".to_string(),
            filename: "x.txt".to_string(),
            media_type: None,
        },
    )
    .await
    .unwrap_err();
    let slash = attach(
        &fx.ctx,
        AttachParams {
            changeset: fx.handle.clone(),
            concept: CONCEPT.to_string(),
            filename: "sub/x.txt".to_string(),
            media_type: None,
        },
    )
    .await
    .unwrap_err();

    assert_eq!(nested.kind(), "InvalidPath");
    assert_eq!(slash.kind(), "InvalidPath");
}

#[tokio::test(flavor = "multi_thread")]
async fn attach_inline_rejects_both_or_neither() {
    let fx = fixture(|_| {}).await;

    let both = attach_inline(&fx.ctx, inline(&fx, "x.txt", Some("a"), Some("YQ==")))
        .await
        .unwrap_err();
    let neither = attach_inline(&fx.ctx, inline(&fx, "x.txt", None, None))
        .await
        .unwrap_err();
    let fine = attach_inline(&fx.ctx, inline(&fx, "x.txt", Some("hello"), None))
        .await
        .unwrap();
    let bytes = attach_inline(&fx.ctx, inline(&fx, "y.bin", None, Some("AAECAw==")))
        .await
        .unwrap();

    assert_eq!(both.kind(), "Refused");
    assert_eq!(neither.kind(), "Refused");
    assert_eq!((fine.path.as_str(), fine.size), ("/a.files/x.txt", 5));
    assert_eq!(bytes.size, 4);
}

#[tokio::test(flavor = "multi_thread")]
async fn attach_inline_over_the_inline_limit_is_too_large() {
    let fx = fixture(|config| config.attachments.inline_max = bytesize::ByteSize::b(4)).await;

    let error = attach_inline(&fx.ctx, inline(&fx, "x.txt", Some("12345"), None))
        .await
        .unwrap_err();

    assert_eq!(error.kind(), "AttachmentTooLarge");
    assert_eq!(fx.count("attachment_uploads").await, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn attach_returns_a_link_and_a_curl_command() {
    let fx = fixture(|_| {}).await;

    let link = attach(
        &fx.ctx,
        AttachParams {
            changeset: fx.handle.clone(),
            concept: CONCEPT.to_string(),
            filename: "x.txt".to_string(),
            media_type: None,
        },
    )
    .await
    .unwrap();

    assert!(link
        .upload_url
        .starts_with("https://example.com/attachments/upload/"));
    assert!(link.command.contains(&link.upload_url));
    assert_eq!(link.max_bytes, 50 * 1024 * 1024);
}

#[tokio::test(flavor = "multi_thread")]
async fn attachment_tools_refuse_in_a_catalog_that_is_not_ready_naming_the_paths() {
    let fx =
        crate::attachments::testing::fixture_with(&[("a.files/legacy.txt", "ordinary")], |_| {})
            .await;

    let error = attach_inline(&fx.ctx, inline(&fx, "x.txt", Some("hi"), None))
        .await
        .unwrap_err();

    assert_eq!(error.kind(), "Refused");
    assert!(error.to_string().contains("a.files/legacy.txt"), "{error}");
    assert_eq!(fx.count("attachment_blobs").await, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn content_written_while_disabled_is_not_reinterpreted_when_enabled() {
    // Ordinary content under a `.files` folder keeps the catalog from becoming
    // ready, so enabling attachments does not turn it into a manifest.
    let fx =
        crate::attachments::testing::fixture_with(&[("a.files/old.txt", "ordinary")], |_| {}).await;

    let error = stage(&fx, "new.txt", b"x", None).await.unwrap_err();

    assert_eq!(error.kind(), "Refused");
    assert!(fx.entries().await.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn ingest_writes_roll_back_together() {
    let fx = fixture(|_| {}).await;
    let pinned = fx
        .ctx
        .changeset(&fx.handle, crate::store::keys::Access::Write)
        .await
        .unwrap();
    let fault: ingest::Fault = Box::new(|| {
        Err(OkfError::Refused {
            reason: "injected".to_string(),
        })
    });

    let error = ingest::stage_with_fault(
        &fx.ctx,
        &pinned,
        &path("notes.txt"),
        Source::Bytes(Bytes::from_static(b"some text")),
        None,
        None,
        Some(fault),
    )
    .await
    .unwrap_err();

    assert_eq!(error.kind(), "Refused");
    // The blob row, the text row and the staged manifest are one transaction.
    assert_eq!(fx.count("attachment_blobs").await, 0);
    assert_eq!(fx.count("attachment_text").await, 0);
    assert!(manifest(&fx, "notes.txt").await.is_none());
    // The intent row is not finalized: the sweep (Task 9) owns it.
    assert_eq!(fx.count("attachment_uploads").await, 1);
    let finalized: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM attachment_uploads WHERE finalized_at IS NOT NULL",
    )
    .fetch_one(&fx.pool())
    .await
    .unwrap();
    assert_eq!(finalized, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn finalize_refuses_a_missing_intent_before_writing_any_object() {
    let fx = fixture(|_| {}).await;
    let app = &fx.test.app;
    let catalog = ingest::catalog_row(app, fx.catalog_id().await)
        .await
        .unwrap();
    let target = ingest::Target {
        changeset_id: None,
        path: "a.files/x.txt",
    };
    let prepared = ingest::prepare(
        app,
        &catalog,
        Source::Bytes(Bytes::from_static(b"hello")),
        &target,
    )
    .await
    .unwrap();
    sqlx::query("DELETE FROM attachment_uploads WHERE id = $1")
        .bind(prepared.intent)
        .execute(&fx.pool())
        .await
        .unwrap();
    let bucket = ingest::BucketHandle::open(app, &catalog).await.unwrap();
    let objects_before = fx.objects();
    let mut tx = fx.pool().begin().await.unwrap();
    let finalizing = ingest::Finalizing {
        catalog_id: catalog.id,
        bucket: &bucket,
        now: chrono::Utc::now(),
        published_at: None,
    };

    let error = ingest::finalize(&mut *tx, &finalizing, &[prepared])
        .await
        .unwrap_err();
    drop(tx);

    assert_eq!(error.kind(), "Refused");
    // Nothing was promoted to a content key: only the temporary object is there.
    assert_eq!(fx.objects(), objects_before);
    assert_eq!(fx.count("attachment_blobs").await, 0);
}

/// Runs `body` on a runtime whose threads have a large stack: the AWS SDK's
/// futures are deep in a debug build, and the default 2 MiB is not enough for
/// them under the ingest pipeline.
fn on_big_stack<F: std::future::Future<Output = ()>>(body: F) {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_stack_size(32 * 1024 * 1024)
        .build()
        .expect("a runtime")
        .block_on(body);
}

#[test]
fn versioned_bucket_ingest_leaves_no_tmp_version() {
    // `block_on` runs the body on this thread, so give that thread the stack too.
    std::thread::Builder::new()
        .stack_size(32 * 1024 * 1024)
        .spawn(|| on_big_stack(versioned_bucket_ingest()))
        .expect("a thread")
        .join()
        .expect("the test passed");
}

async fn versioned_bucket_ingest() {
    let prefix = format!("t-{}", uuid::Uuid::new_v4());
    let Some(row) = crate::attachments::store::s3::tests::versioned_row(&prefix).await else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let mut config = crate::attachments::testing::enabled_config(dir.path());
    config.attachments.default_bucket = Some(row);
    let (test, ctx) = crate::attachments::testing::app_and_user(config, &[]).await;
    let handle = crate::mcp::testing::open(&ctx).await;

    let done = attach_inline(
        &ctx,
        AttachInlineParams {
            changeset: handle,
            concept: CONCEPT.to_string(),
            filename: "notes.txt".to_string(),
            text: Some("versioned bytes".to_string()),
            base64: None,
            media_type: None,
        },
    )
    .await
    .unwrap();

    assert_eq!(done.size, 15);
    // A plain delete would leave versions and a delete marker under tmp/.
    assert_eq!(
        crate::attachments::store::s3::tests::tmp_versions(&prefix).await,
        Vec::<String>::new()
    );
    drop(test);
}

/// Words that make a text just under the default `text_capture_max` (1 MiB),
/// with a `tsvector` over PostgreSQL's cap.
const HIGH_VOCABULARY_WORDS: u64 = 116_000;

#[tokio::test(flavor = "multi_thread")]
async fn text_whose_tsvector_is_too_long_is_staged_with_a_searchable_prefix() {
    let fx = fixture(|config| config.attachments.inline_max = bytesize::ByteSize::mib(1)).await;
    let text = high_vocabulary_text(HIGH_VOCABULARY_WORDS);
    assert!(text.len() < 1 << 20, "the text is within text_capture_max");

    let staged = stage(&fx, "vocab.txt", text.as_bytes(), None)
        .await
        .expect("the file is staged, not refused");

    assert_eq!(staged.size, text.len() as u64);
    assert_eq!(fx.count("attachment_blobs").await, 1);
    assert_eq!(fx.count("attachment_text").await, 1);
    let kept: String = sqlx::query_scalar("SELECT text FROM attachment_text")
        .fetch_one(&fx.pool())
        .await
        .unwrap();
    assert!(
        !kept.is_empty() && kept.len() < text.len(),
        "a prefix is kept"
    );
    assert!(text.starts_with(&kept), "the kept text is a prefix");
    let first_word = text.split(' ').next().unwrap();
    let found: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM attachment_text WHERE tsv @@ plainto_tsquery('simple', $1)",
    )
    .bind(first_word)
    .fetch_one(&fx.pool())
    .await
    .unwrap();
    assert_eq!(found, 1, "search finds a word of the prefix");
    // The inline text must not pass a prefix off as the file.
    let inline = crate::mcp::attachments::get_attachment(
        &fx.ctx,
        crate::mcp::attachments::GetAttachmentParams {
            path: "/a.files/vocab.txt".to_string(),
            catalog: None,
            revision: None,
            changeset: Some(fx.handle.clone()),
            inline: true,
        },
    )
    .await;
    assert!(
        matches!(&inline, Err(OkfError::Refused { reason }) if reason.contains("only part")),
        "{inline:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn moving_oversized_text_leaves_no_savepoint_open() {
    let fx = fixture(|_| {}).await;
    let catalog_id = fx.catalog_id().await;
    let text = high_vocabulary_text(HIGH_VOCABULARY_WORDS);
    let digest = vec![7u8; 32];
    let intent = uuid::Uuid::new_v4();
    let mut tx = fx.pool().begin().await.unwrap();
    sqlx::query(
        "INSERT INTO attachment_blobs (catalog_id, sha256, size, created_at, incarnation) \
         VALUES ($1, $2, 1, now(), $3)",
    )
    .bind(catalog_id)
    .bind(&digest)
    .bind(uuid::Uuid::new_v4())
    .execute(&mut *tx)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO attachment_uploads (id, catalog_id, sha256, captured_text, created_at) \
         VALUES ($1, $2, $3, $4, now())",
    )
    .bind(intent)
    .bind(catalog_id)
    .bind(&digest)
    .bind(&text)
    .execute(&mut *tx)
    .await
    .unwrap();

    ingest::move_text(&mut *tx, intent).await.unwrap();

    let stored: i64 = sqlx::query_scalar("SELECT count(*) FROM attachment_text")
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    assert_eq!(stored, 1, "the oversized text was stored as a prefix");
    // Every savepoint `move_text` opened is released: naming it again fails.
    let leftover = sqlx::query("RELEASE SAVEPOINT attachment_text_insert")
        .execute(&mut *tx)
        .await;
    assert!(leftover.is_err(), "a savepoint was left open");
}
