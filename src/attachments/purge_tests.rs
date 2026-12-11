//! Owner purge (plan Task 14, issue #1382): the core in `attachments::purge`
//! and the `purge_attachment` tool. Every refusal test proves the refusal
//! wrote nothing; the guards were revert-checked (see the PR).

use std::collections::BTreeSet;

use crate::attachments::ingest;
use crate::attachments::manifest::{Digest, Manifest};
use crate::attachments::purge::{
    commit_purge, purge_in_catalog, PurgeArgs, PurgeReport, PurgedPath,
};
use crate::attachments::testing::{fixture, Fixture};
use crate::error::OkfError;
use crate::mcp::attachments::{
    attach_inline, get_attachment, purge_attachment, AttachInlineParams, GetAttachmentParams,
    PurgeAttachmentParams,
};
use crate::mcp::changesets::{publish, revert, PublishParams, RevertParams};
use crate::mcp::testing::open;
use crate::store::audit::AuditActor;
use crate::store::keys::Access;

const PIC: &str = "diagram text\n";
const OTHER: &str = "another picture\n";
const PATH: &str = "a.files/pic.txt";

/// Stages `text` as `name` of `a.md` in `handle`.
async fn stage(fx: &Fixture, handle: &str, name: &str, text: &str) {
    // Boxed: ingest's future is large, and a test holds several on a small stack.
    Box::pin(attach_inline(
        &fx.ctx,
        AttachInlineParams {
            changeset: handle.to_string(),
            concept: "a.md".to_string(),
            filename: name.to_string(),
            text: Some(text.to_string()),
            base64: None,
            media_type: None,
        },
    ))
    .await
    .expect("stage the attachment");
}

/// Publishes `handle`.
async fn publish_handle(fx: &Fixture, handle: &str) {
    publish(
        &fx.ctx,
        PublishParams {
            message: "attach".to_string(),
            changeset: handle.to_string(),
            override_lint: false,
        },
    )
    .await
    .expect("publish");
}

/// Stages `text` as `name` in a changeset of its own and publishes it.
async fn publish_file(fx: &Fixture, name: &str, text: &str) {
    let handle = open(&fx.ctx).await;
    stage(fx, &handle, name, text).await;
    publish_handle(fx, &handle).await;
}

/// The SHA-256 of `text`'s bytes.
fn digest_of(text: &str) -> Digest {
    use sha2::{Digest as _, Sha256};
    Digest::from_bytes(Sha256::digest(text.as_bytes()).into())
}

/// The manifest stored as the current document of `path`.
async fn current(fx: &Fixture, path: &str) -> Manifest {
    let bytes: Vec<u8> =
        sqlx::query_scalar("SELECT content FROM documents WHERE catalog_id = $1 AND path = $2")
            .bind(fx.catalog_id().await)
            .bind(path)
            .fetch_one(&fx.pool())
            .await
            .expect("the document");
    Manifest::from_bytes(&bytes).expect("a manifest")
}

/// Whether `manifest` is a tombstone.
fn is_purged(manifest: &Manifest) -> bool {
    matches!(manifest, Manifest::Purged { .. })
}

/// Everything a purge can change, to compare before and after a refusal: the
/// manifest rows, the generation, the audit count, the row counts and the
/// object count.
async fn snapshot(fx: &Fixture) -> Vec<(String, Vec<u8>)> {
    let pool = fx.pool();
    let mut rows: Vec<(String, Vec<u8>)> = sqlx::query_as(
        "SELECT 'doc:' || path, content FROM documents WHERE kind = 'attachment' \
         UNION ALL SELECT 'rev:' || path || ':' || revision, content FROM revisions \
         WHERE attachment_manifest AND content IS NOT NULL \
         UNION ALL SELECT 'ent:' || path, content FROM changeset_entries \
         WHERE attachment_manifest AND content IS NOT NULL ORDER BY 1",
    )
    .fetch_all(&pool)
    .await
    .expect("manifest rows");
    let generation: i64 = sqlx::query_scalar("SELECT generation FROM catalog_state")
        .fetch_one(&pool)
        .await
        .expect("generation");
    let audits: i64 = sqlx::query_scalar("SELECT count(*) FROM catalog_audit_entries")
        .fetch_one(&pool)
        .await
        .expect("audit count");
    rows.push((format!("meta:{generation}:{audits}"), Vec::new()));
    rows.push((
        format!(
            "counts:{}:{}:{}:{}",
            fx.count("attachment_blobs").await,
            fx.count("attachment_text").await,
            fx.count("attachment_uploads").await,
            fx.objects()
        ),
        Vec::new(),
    ));
    rows
}

/// The purge arguments of an owner.
fn owner_args<'a>(actor: &'a AuditActor, user: &'a str) -> PurgeArgs<'a> {
    PurgeArgs {
        actor,
        reason: Some("a legal request"),
        owner: Some(user),
        receipt: None,
    }
}

/// The catalog's registry row.
async fn row(fx: &Fixture) -> crate::store::catalogs::CatalogRow {
    ingest::catalog_row(&fx.test.app, fx.catalog_id().await)
        .await
        .expect("the catalog row")
}

/// `users.id` of the user named `name`.
async fn user_id_of(fx: &Fixture, name: &str) -> String {
    sqlx::query_scalar("SELECT id FROM users WHERE name = $1")
        .bind(name)
        .fetch_one(fx.test.app.accounts().executor())
        .await
        .expect("the user")
}

fn tool(path: &str, digest: &Digest) -> PurgeAttachmentParams {
    PurgeAttachmentParams {
        catalog: None,
        path: path.to_string(),
        sha256: digest.to_string(),
    }
}

/// A fixture whose `a.md` holds `pic.txt` as revision 1 (PIC) and revision 2
/// (OTHER), plus a staged copy of PIC as `copy.txt` in an open changeset.
async fn history() -> Fixture {
    let fx = fixture(|_| {}).await;
    publish_file(&fx, "pic.txt", PIC).await;
    publish_file(&fx, "pic.txt", OTHER).await;
    let open_handle = open(&fx.ctx).await;
    stage(&fx, &open_handle, "copy.txt", PIC).await;
    fx
}

#[tokio::test]
async fn purge_tombstones_every_revision_and_open_changeset() {
    let fx = history().await;
    let digest = digest_of(PIC);
    let before = fx.objects();

    let report = Box::pin(purge_attachment(&fx.ctx, tool(PATH, &digest)))
        .await
        .expect("an owner purges");

    assert_eq!(report.catalog, "pg");
    let paths: BTreeSet<_> = report.paths.iter().map(|p| p.path.clone()).collect();
    assert_eq!(
        paths,
        BTreeSet::from([
            "/a.files/copy.txt".to_string(),
            "/a.files/pic.txt".to_string()
        ])
    );
    let pic = report.paths.iter().find(|p| p.path == "/a.files/pic.txt");
    assert_eq!(
        pic,
        Some(&PurgedPath {
            path: "/a.files/pic.txt".to_string(),
            revisions: vec![1],
            revision_count: 1,
        })
    );
    // The current document holds OTHER and is untouched; the old revision is a tombstone.
    assert!(!is_purged(&current(&fx, PATH).await));
    let revision_1: Vec<u8> = sqlx::query_scalar(
        "SELECT content FROM revisions WHERE catalog_id = $1 AND path = $2 AND revision = 1",
    )
    .bind(fx.catalog_id().await)
    .bind(PATH)
    .fetch_one(&fx.pool())
    .await
    .unwrap();
    assert!(is_purged(&Manifest::from_bytes(&revision_1).unwrap()));
    // The staged entry too, and the blob and its text are gone.
    let entry: Vec<u8> =
        sqlx::query_scalar("SELECT content FROM changeset_entries WHERE path = 'a.files/copy.txt'")
            .fetch_one(&fx.pool())
            .await
            .unwrap();
    assert!(is_purged(&Manifest::from_bytes(&entry).unwrap()));
    assert_eq!(fx.count("attachment_blobs").await, 1, "OTHER's blob stays");
    assert_eq!(fx.count("attachment_text").await, 1);
    assert_eq!(fx.objects(), before - 1, "one content object deleted");
}

#[tokio::test]
async fn a_repeat_purge_is_idempotent_and_reports_nothing() {
    let fx = history().await;
    let digest = digest_of(PIC);
    Box::pin(purge_attachment(&fx.ctx, tool(PATH, &digest)))
        .await
        .expect("first");
    let after_first = snapshot(&fx).await;

    let again = Box::pin(purge_attachment(&fx.ctx, tool(PATH, &digest)))
        .await
        .expect("a repeat succeeds");

    assert_eq!(
        again,
        PurgeReport {
            catalog: "pg".to_string(),
            paths: Vec::new(),
            rewritten: 0,
            path_count: 0,
            truncated: false,
        }
    );
    assert_eq!(snapshot(&fx).await, after_first, "a repeat changes nothing");
}

#[tokio::test]
async fn reverting_to_a_purged_revision_restores_the_tombstone() {
    let fx = history().await;
    Box::pin(purge_attachment(&fx.ctx, tool(PATH, &digest_of(PIC))))
        .await
        .expect("purge");
    let handle = open(&fx.ctx).await;

    revert(
        &fx.ctx,
        RevertParams {
            path: format!("/{PATH}"),
            revision: 1,
            expected_revision: None,
            changeset: handle.clone(),
        },
    )
    .await
    .expect("revert stages the tombstone");
    publish_handle(&fx, &handle).await;

    assert!(is_purged(&current(&fx, PATH).await));
    let download = get_attachment(
        &fx.ctx,
        GetAttachmentParams {
            path: format!("/{PATH}"),
            catalog: None,
            revision: None,
            changeset: None,
            inline: true,
        },
    )
    .await;
    assert!(
        matches!(download, Err(OkfError::AttachmentPurged { .. })),
        "{download:?}"
    );
}

#[tokio::test]
async fn a_user_who_does_not_own_the_catalog_is_refused_and_nothing_is_written() {
    let fx = history().await;
    crate::db::another_user(fx.test.app.accounts().executor(), "bob").await;
    let digest = digest_of(PIC);
    let before = snapshot(&fx).await;
    let catalog = row(&fx).await;
    let actor = AuditActor::cli();

    // The core refuses a non-owner under the membership lock.
    let refused = Box::pin(purge_in_catalog(
        &fx.test.app,
        &catalog,
        &digest,
        &owner_args(&actor, &user_id_of(&fx, "bob").await),
    ))
    .await;
    assert!(
        matches!(refused, Err(OkfError::Forbidden { .. })),
        "{refused:?}"
    );
    assert_eq!(snapshot(&fx).await, before, "the refusal wrote nothing");

    // The tool refuses a read-only key before it looks at the files.
    let secret = crate::mcp::testing::stored_secret_of(
        &fx.test,
        crate::db::TEST_USER,
        "reader",
        Access::Read,
        &["pg"],
        false,
    )
    .await;
    let reader = crate::mcp::testing::context(
        &fx.test,
        crate::mcp::testing::cached_principal(&fx.test, &secret).await,
        None,
    );
    let refused = Box::pin(purge_attachment(&reader, tool(PATH, &digest))).await;
    assert!(
        matches!(refused, Err(OkfError::Forbidden { .. })),
        "{refused:?}"
    );
    assert_eq!(snapshot(&fx).await, before, "the read key wrote nothing");
}

#[tokio::test]
async fn a_bad_digest_a_bad_path_and_a_mismatch_are_refused_and_write_nothing() {
    let fx = history().await;
    let before = snapshot(&fx).await;

    let bad_digest = Box::pin(purge_attachment(
        &fx.ctx,
        PurgeAttachmentParams {
            catalog: None,
            path: PATH.to_string(),
            sha256: "nothex".to_string(),
        },
    ))
    .await;
    assert!(bad_digest.is_err());
    let bad_path = Box::pin(purge_attachment(&fx.ctx, tool("a.md", &digest_of(PIC)))).await;
    assert!(
        matches!(bad_path, Err(OkfError::InvalidPath { .. })),
        "{bad_path:?}"
    );
    // A digest the path never held.
    let mismatch = Box::pin(purge_attachment(
        &fx.ctx,
        tool(PATH, &digest_of("never attached\n")),
    ))
    .await;
    assert!(
        matches!(mismatch, Err(OkfError::NotFound { .. })),
        "{mismatch:?}"
    );
    assert_eq!(snapshot(&fx).await, before, "every refusal wrote nothing");
}

#[tokio::test]
async fn a_failed_object_delete_rolls_the_purge_back() {
    let fx = fixture(|_| {}).await;
    let memory = fx.presigned_memory_bucket().await;
    publish_file(&fx, "pic.txt", PIC).await;
    let before = snapshot(&fx).await;
    let digest = digest_of(PIC);

    memory.fail_next(1);
    let failed = Box::pin(purge_attachment(&fx.ctx, tool(PATH, &digest))).await;

    assert!(failed.is_err(), "the delete failed: {failed:?}");
    assert_eq!(snapshot(&fx).await, before, "the rows were rolled back");
    // Run again: it finishes the job.
    let done = Box::pin(purge_attachment(&fx.ctx, tool(PATH, &digest)))
        .await
        .expect("a re-run completes");
    assert_eq!(done.paths.len(), 1);
    assert_eq!(fx.count("attachment_blobs").await, 0);
}

#[tokio::test]
async fn a_committed_purge_has_bumped_the_generation_with_the_tombstones() {
    let fx = fixture(|_| {}).await;
    publish_file(&fx, "pic.txt", PIC).await;
    let catalog = row(&fx).await;
    let actor = AuditActor::cli();
    let user = user_id_of(&fx, crate::db::TEST_USER).await;

    let committed = commit_purge(
        &fx.test.app,
        &catalog,
        &digest_of(PIC),
        &owner_args(&actor, &user),
    )
    .await
    .expect("commit");

    // The generation moved in the same transaction as the tombstones.
    let generation: i64 = sqlx::query_scalar("SELECT generation FROM catalog_state")
        .fetch_one(&fx.pool())
        .await
        .unwrap();
    assert_eq!(
        committed.change.map(|change| change.generation),
        Some(generation)
    );
    assert!(is_purged(&current(&fx, PATH).await));
}

#[tokio::test]
async fn purge_is_recorded_in_the_audit_log_with_its_reason() {
    let fx = fixture(|_| {}).await;
    publish_file(&fx, "pic.txt", PIC).await;
    let catalog = row(&fx).await;
    let actor = AuditActor::cli();
    let user = user_id_of(&fx, crate::db::TEST_USER).await;

    Box::pin(purge_in_catalog(
        &fx.test.app,
        &catalog,
        &digest_of(PIC),
        &owner_args(&actor, &user),
    ))
    .await
    .expect("purge");

    let details: serde_json::Value = sqlx::query_scalar(
        "SELECT details FROM catalog_audit_entries WHERE action = 'catalog.attachment_purged'",
    )
    .fetch_one(&fx.pool())
    .await
    .expect("one audit entry");
    assert_eq!(details["sha256"], digest_of(PIC).to_string());
    assert_eq!(details["reason"], "a legal request");
    assert_eq!(details["path_count"], 1);
}

#[tokio::test]
async fn a_staged_manifest_whose_bytes_were_purged_reads_as_purged() {
    let fx = fixture(|_| {}).await;
    publish_file(&fx, "pic.txt", PIC).await;
    stage(&fx, &fx.handle, "copy.txt", PIC).await;

    Box::pin(purge_attachment(&fx.ctx, tool(PATH, &digest_of(PIC))))
        .await
        .expect("purge");

    let staged = get_attachment(
        &fx.ctx,
        GetAttachmentParams {
            path: "/a.files/copy.txt".to_string(),
            catalog: None,
            revision: None,
            changeset: Some(fx.handle.clone()),
            inline: true,
        },
    )
    .await;
    assert!(
        matches!(staged, Err(OkfError::AttachmentPurged { .. })),
        "{staged:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_upload_whose_digest_was_known_at_purge_must_restart() {
    let fx = fixture(|_| {}).await;
    let app = &fx.test.app;
    let catalog = row(&fx).await;
    let target = ingest::Target {
        changeset_id: None,
        path: "a.files/x.txt",
    };
    let prepared = ingest::prepare(
        app,
        &catalog,
        ingest::Source::Bytes(bytes::Bytes::from_static(b"hello")),
        &target,
    )
    .await
    .expect("prepare");
    let actor = AuditActor::cli();

    // The intent names the digest, so the purge takes it and its temporary copy.
    let report = Box::pin(purge_in_catalog(
        app,
        &catalog,
        &prepared.sha256,
        &PurgeArgs {
            actor: &actor,
            reason: Some("a legal request"),
            owner: None,
            receipt: None,
        },
    ))
    .await
    .expect("purge");
    assert!(report.paths.is_empty(), "only an intent named it");
    assert_eq!(fx.count("attachment_uploads").await, 0);

    let bucket = ingest::BucketHandle::open(app, &catalog).await.unwrap();
    let mut tx = fx.pool().begin().await.unwrap();
    let finalizing = ingest::Finalizing {
        catalog_id: catalog.id,
        bucket: &bucket,
        now: chrono::Utc::now(),
        published_at: None,
    };
    let refused = ingest::finalize(&mut *tx, &finalizing, &[prepared]).await;
    drop(tx);
    assert_eq!(refused.unwrap_err().kind(), "Refused");
    assert_eq!(fx.count("attachment_blobs").await, 0);
    assert_eq!(fx.objects(), 0, "no temporary or content object remains");
}

#[tokio::test(flavor = "multi_thread")]
async fn purge_frees_quota() {
    let fx = fixture(|config| {
        config.attachments.default_catalog_quota = bytesize::ByteSize::b(15);
    })
    .await;
    let first = "0123456789";
    let second = "abcdefghij";
    publish_file(&fx, "one.txt", first).await;
    let handle = open(&fx.ctx).await;
    let full = Box::pin(attach_inline(
        &fx.ctx,
        AttachInlineParams {
            changeset: handle.clone(),
            concept: "a.md".to_string(),
            filename: "two.txt".to_string(),
            text: Some(second.to_string()),
            base64: None,
            media_type: None,
        },
    ))
    .await;
    assert_eq!(full.unwrap_err().kind(), "AttachmentQuotaExceeded");

    Box::pin(purge_attachment(
        &fx.ctx,
        tool("a.files/one.txt", &digest_of(first)),
    ))
    .await
    .expect("purge");

    stage(&fx, &handle, "two.txt", second).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_download_link_minted_before_a_purge_and_reupload_is_410() {
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use tower::ServiceExt;

    let fx = fixture(|_| {}).await;
    publish_file(&fx, "notes.txt", "secret-ish bytes\n").await;
    let link = get_attachment(
        &fx.ctx,
        GetAttachmentParams {
            path: "a.files/notes.txt".to_string(),
            catalog: None,
            revision: None,
            changeset: None,
            inline: false,
        },
    )
    .await
    .expect("a link");
    let uri = link.download_url.expect("a proxy link");
    let uri = uri
        .strip_prefix("https://example.com")
        .unwrap_or(&uri)
        .to_string();

    Box::pin(purge_attachment(
        &fx.ctx,
        tool("a.files/notes.txt", &digest_of("secret-ish bytes\n")),
    ))
    .await
    .expect("purge");
    fx.expire_purge_holds().await;
    publish_file(&fx, "again.txt", "secret-ish bytes\n").await;

    let response = crate::http::router(
        std::sync::Arc::clone(&fx.test.app),
        &tokio_util::sync::CancellationToken::new(),
    )
    .oneshot(Request::builder().uri(&uri).body(Body::empty()).unwrap())
    .await
    .expect("the router answers");
    assert_eq!(response.status(), StatusCode::GONE);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_long_history_is_purged_in_batches_and_reported_in_bounded_form() {
    use crate::attachments::purge::MAX_REVISIONS_LISTED;

    let fx = fixture(|_| {}).await;
    publish_file(&fx, "pic.txt", PIC).await;
    // 1,299 more revisions of the same manifest: three batches of 500.
    sqlx::query(
        "INSERT INTO revisions (catalog_id, path, revision, op, content, executable, actor, \
         message, created_at, attachment_manifest) \
         SELECT r.catalog_id, r.path, g, 'update', r.content, r.executable, r.actor, r.message, \
                r.created_at, true \
         FROM revisions r, generate_series(2, 1300) g WHERE r.path = $1 AND r.revision = 1",
    )
    .bind(PATH)
    .execute(&fx.pool())
    .await
    .expect("seed a long history");

    let report = Box::pin(purge_attachment(&fx.ctx, tool(PATH, &digest_of(PIC))))
        .await
        .expect("purge");

    let pic = &report.paths[0];
    assert_eq!(pic.revision_count, 1300);
    assert_eq!(
        pic.revisions.len(),
        MAX_REVISIONS_LISTED,
        "the sample is capped"
    );
    assert_eq!(pic.revisions[0], 1);
    assert_eq!(report.rewritten, 1301, "1300 revisions and the document");
    let live: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM revisions WHERE path = $1 \
         AND position(convert_to('\"purged\"', 'UTF8') IN content) = 0",
    )
    .bind(PATH)
    .fetch_one(&fx.pool())
    .await
    .unwrap();
    assert_eq!(live, 0, "every revision is a tombstone");
    let details: serde_json::Value = sqlx::query_scalar(
        "SELECT details FROM catalog_audit_entries WHERE action = 'catalog.attachment_purged'",
    )
    .fetch_one(&fx.pool())
    .await
    .unwrap();
    assert_eq!(
        details["paths"][0]["revisions"].as_array().unwrap().len(),
        20
    );
    assert_eq!(details["paths"][0]["revision_count"], 1300);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_upload_still_streaming_across_a_purge_is_kept_as_new() {
    use crate::attachments::purge::{commit_purge_with, Pause};
    use futures_util::StreamExt as _;
    use std::sync::Arc;
    use tokio::sync::Notify;

    let fx = fixture(|_| {}).await;
    let app = Arc::clone(&fx.test.app);
    let catalog = row(&fx).await;
    let release = Arc::new(Notify::new());
    let held = Arc::clone(&release);
    // The bytes arrive, then the stream waits for `release` before it ends.
    let tail = futures_util::stream::once(async move { held.notified().await })
        .filter_map(|()| async { None::<Result<bytes::Bytes, std::io::Error>> });
    let body: crate::attachments::store::BodyStream = Box::pin(
        futures_util::stream::iter(vec![Ok(bytes::Bytes::from_static(b"hello"))]).chain(tail),
    );
    let upload = {
        let (app, catalog) = (Arc::clone(&app), catalog.clone());
        tokio::spawn(async move {
            let target = ingest::Target {
                changeset_id: None,
                path: "a.files/x.txt",
            };
            ingest::prepare(&app, &catalog, ingest::Source::Stream(body, 100), &target).await
        })
    };
    // Wait for the intent (its digest is still NULL).
    tokio::time::timeout(std::time::Duration::from_secs(20), async {
        while fx.count("attachment_uploads").await == 0 {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the intent appears");

    let pause = Pause {
        reached: Arc::new(Notify::new()),
        resume: Arc::new(Notify::new()),
    };
    let purge = {
        let (app, catalog, pause) = (Arc::clone(&app), catalog.clone(), pause.clone());
        tokio::spawn(async move {
            let actor = AuditActor::cli();
            let args = PurgeArgs {
                actor: &actor,
                reason: None,
                owner: None,
                receipt: None,
            };
            commit_purge_with(&app, &catalog, &digest_of("hello"), &args, Some(&pause)).await
        })
    };
    // The purge has inventoried its intents (none: the digest is NULL) ...
    tokio::time::timeout(std::time::Duration::from_secs(20), pause.reached.notified())
        .await
        .expect("the purge reaches the pause");
    // ... then the upload's stream ends and it records the digest ...
    release.notify_one();
    let prepared = tokio::time::timeout(std::time::Duration::from_secs(20), upload)
        .await
        .expect("the upload finishes")
        .expect("joined")
        .expect("prepared");
    // ... and only then does the purge act.
    pause.resume.notify_one();
    purge.await.expect("joined").expect("purge commits");

    assert_eq!(
        fx.count("attachment_uploads").await,
        1,
        "the intent survives"
    );
    assert_eq!(fx.objects(), 1, "its temporary copy survives");
    let bucket = ingest::BucketHandle::open(&app, &catalog).await.unwrap();
    let mut tx = fx.pool().begin().await.unwrap();
    let finalizing = ingest::Finalizing {
        catalog_id: catalog.id,
        bucket: &bucket,
        now: chrono::Utc::now(),
        published_at: None,
    };
    // Inside the hold the purged digest is refused, under the digest lock.
    let refused = ingest::finalize(&mut *tx, &finalizing, std::slice::from_ref(&prepared)).await;
    assert!(
        matches!(&refused, Err(OkfError::Refused { reason }) if reason.starts_with("this content was purged recently")),
        "{refused:?}"
    );
    drop(tx);
    fx.expire_purge_holds().await;
    let mut tx = fx.pool().begin().await.unwrap();
    ingest::finalize(&mut *tx, &finalizing, &[prepared])
        .await
        .expect("it finalizes as a new upload of those bytes");
    tx.commit().await.unwrap();
    assert_eq!(fx.count("attachment_blobs").await, 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn many_intents_are_purged_in_batches_with_their_temporary_objects() {
    use crate::attachments::store::{body_from_bytes, AttachmentStore as _, ObjectKey};

    let fx = fixture(|_| {}).await;
    let memory = fx.presigned_memory_bucket().await;
    publish_file(&fx, "pic.txt", PIC).await;
    let digest = digest_of(PIC);
    // 1,200 finalized intents naming the digest (three batches of 500), and a
    // temporary object, with two versions, for three of them spread across
    // the batches.
    sqlx::query(
        "INSERT INTO attachment_uploads (id, catalog_id, sha256, finalized_at, created_at) \
         SELECT gen_random_uuid(), $1, $2, now(), now() FROM generate_series(1, 1200)",
    )
    .bind(fx.catalog_id().await)
    .bind(digest.as_bytes().as_slice())
    .execute(&fx.pool())
    .await
    .expect("seed intents");
    let ids: Vec<uuid::Uuid> = sqlx::query_scalar(
        "SELECT id FROM attachment_uploads WHERE sha256 = $1 ORDER BY id \
         OFFSET 0 LIMIT 1200",
    )
    .bind(digest.as_bytes().as_slice())
    .fetch_all(&fx.pool())
    .await
    .unwrap();
    let catalog = row(&fx).await;
    let bucket = ingest::BucketHandle::open(&fx.test.app, &catalog)
        .await
        .unwrap();
    let sampled = [ids[0], ids[600], ids[1199]];
    for id in sampled {
        let key = ObjectKey::tmp(&bucket.prefix, id);
        for _ in 0..2 {
            memory
                .put_stream(&key, body_from_bytes(bytes::Bytes::from_static(b"x")), 10)
                .await
                .unwrap();
        }
    }

    Box::pin(purge_attachment(&fx.ctx, tool(PATH, &digest)))
        .await
        .expect("purge");

    assert_eq!(fx.count("attachment_uploads").await, 0);
    for id in sampled {
        let head = memory.head(&ObjectKey::tmp(&bucket.prefix, id)).await;
        assert_eq!(head.unwrap(), None, "every version of tmp/{id} is gone");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_finalized_intent_whose_tmp_cleanup_failed_is_removed_by_a_purge() {
    use crate::attachments::manifest::{AttachmentName, AttachmentPath};
    use crate::attachments::store::{AttachmentStore as _, ObjectKey};

    let fx = fixture(|_| {}).await;
    let memory = fx.presigned_memory_bucket().await;
    let pinned = fx
        .ctx
        .changeset(&fx.handle, Access::Write)
        .await
        .expect("pinned");
    // The fault runs after finalize and before the commit: the next store
    // call is the post-commit cleanup of `tmp/{id}`, which then fails (it is
    // best-effort), leaving a finalized intent and its temporary object.
    let failing = std::sync::Arc::clone(&memory);
    let fault: ingest::Fault = Box::new(move || {
        failing.fail_next(1);
        Ok(())
    });
    let path = AttachmentPath::new("a.md", AttachmentName::new("pic.txt").unwrap()).unwrap();
    Box::pin(ingest::stage_with_fault(
        &fx.ctx,
        &pinned,
        &path,
        ingest::Source::Bytes(bytes::Bytes::from_static(PIC.as_bytes())),
        None,
        None,
        Some(fault),
    ))
    .await
    .expect("staged though the cleanup failed");
    publish_handle(&fx, &fx.handle).await;
    let (intent,): (uuid::Uuid,) = sqlx::query_as("SELECT id FROM attachment_uploads")
        .fetch_one(&fx.pool())
        .await
        .expect("the finalized intent is still there");
    let catalog = row(&fx).await;
    let bucket = ingest::BucketHandle::open(&fx.test.app, &catalog)
        .await
        .unwrap();
    let tmp = ObjectKey::tmp(&bucket.prefix, intent);
    assert!(
        memory.head(&tmp).await.unwrap().is_some(),
        "tmp is left over"
    );

    Box::pin(purge_attachment(&fx.ctx, tool(PATH, &digest_of(PIC))))
        .await
        .expect("purge");

    assert_eq!(
        fx.count("attachment_uploads").await,
        0,
        "the intent is gone"
    );
    assert_eq!(
        memory.head(&tmp).await.unwrap(),
        None,
        "no tmp version remains"
    );
    let blob = ObjectKey::blob(&bucket.prefix, catalog.id, &digest_of(PIC));
    assert_eq!(
        memory.head(&blob).await.unwrap(),
        None,
        "no content version remains"
    );
}

/// The manifest staged at `path` in the open changeset `handle`.
async fn staged(fx: &Fixture, path: &str) -> Manifest {
    let bytes: Vec<u8> =
        sqlx::query_scalar("SELECT content FROM changeset_entries WHERE path = $1")
            .bind(path)
            .fetch_one(&fx.pool())
            .await
            .expect("the entry");
    Manifest::from_bytes(&bytes).expect("a manifest")
}

#[tokio::test(flavor = "multi_thread")]
async fn replacement_staging_and_a_purge_paused_at_their_locks_both_complete_purge_first() {
    use crate::attachments::purge::{commit_purge_with, Pause};
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::sync::Notify;

    let fx = fixture(|_| {}).await;
    publish_file(&fx, "pic.txt", PIC).await;
    stage(&fx, &fx.handle, "copy.txt", PIC).await;
    let catalog = row(&fx).await;
    let pause = Pause {
        reached: Arc::new(Notify::new()),
        resume: Arc::new(Notify::new()),
    };
    let actor = AuditActor::cli();
    let args = PurgeArgs {
        actor: &actor,
        reason: None,
        owner: None,
        receipt: None,
    };
    let digest = digest_of(PIC);
    let purge = commit_purge_with(&fx.test.app, &catalog, &digest, &args, Some(&pause));
    let driver = async {
        tokio::time::timeout(Duration::from_secs(20), pause.reached.notified())
            .await
            .expect("the purge pauses holding its locks");
        // The replacement stages a different digest over the entry naming the
        // purged one. Give it two seconds; if it waits on the purge, resume
        // the purge and expect it to finish after.
        let mut replacement = Box::pin(Box::pin(attach_inline(
            &fx.ctx,
            AttachInlineParams {
                changeset: fx.handle.clone(),
                concept: "a.md".to_string(),
                filename: "copy.txt".to_string(),
                text: Some(OTHER.to_string()),
                base64: None,
                media_type: None,
            },
        )));
        let early = tokio::time::timeout(Duration::from_secs(2), &mut replacement)
            .await
            .ok();
        pause.resume.notify_one();
        match early {
            Some(done) => done,
            None => tokio::time::timeout(Duration::from_secs(20), replacement)
                .await
                .expect("the replacement finishes after the purge: no deadlock"),
        }
    };
    let (purged, replaced) = tokio::time::timeout(Duration::from_secs(60), async {
        tokio::join!(purge, driver)
    })
    .await
    .expect("neither side deadlocks");

    purged.expect("the purge completes");
    replaced.expect("the replacement completes");
    match staged(&fx, "a.files/copy.txt").await {
        Manifest::Live { sha256, .. } => assert_eq!(sha256, digest_of(OTHER)),
        Manifest::Purged { .. } => panic!("the replacement must not end as a tombstone"),
    }
    assert!(is_purged(&current(&fx, PATH).await));
    assert_eq!(
        fx.count("attachment_blobs").await,
        1,
        "only OTHER's blob remains"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn replacement_staging_and_a_purge_paused_at_their_locks_both_complete_stager_first() {
    use crate::attachments::purge::commit_purge;
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::sync::Notify;

    let fx = fixture(|_| {}).await;
    publish_file(&fx, "pic.txt", PIC).await;
    stage(&fx, &fx.handle, "copy.txt", PIC).await;
    let catalog = row(&fx).await;
    let stager_holds = Arc::new(Notify::new());
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let purge = {
        let (app, catalog, signal) = (
            Arc::clone(&fx.test.app),
            catalog.clone(),
            Arc::clone(&stager_holds),
        );
        tokio::spawn(async move {
            signal.notified().await;
            let actor = AuditActor::cli();
            let args = PurgeArgs {
                actor: &actor,
                reason: None,
                owner: None,
                receipt: None,
            };
            let first = tokio::time::timeout(
                Duration::from_secs(3),
                commit_purge(&app, &catalog, &digest_of(PIC), &args),
            )
            .await;
            // Whether it finished or is waiting on the stager, let the stager go.
            let _ = release_tx.send(());
            match first {
                Ok(done) => done.map(|_| true),
                // It waited on the stager's locks and was cancelled: run it again.
                Err(_) => commit_purge(&app, &catalog, &digest_of(PIC), &args)
                    .await
                    .map(|_| false),
            }
        })
    };
    // The stager pauses after finalizing its new digest (it holds its
    // changeset and the new digest's lock) and before it writes the entry.
    let pinned = fx
        .ctx
        .changeset(&fx.handle, Access::Write)
        .await
        .expect("pinned");
    let signal = Arc::clone(&stager_holds);
    let fault: ingest::Fault = Box::new(move || {
        signal.notify_one();
        release_rx
            .recv_timeout(Duration::from_secs(30))
            .map_err(|_| OkfError::Refused {
                reason: "the purge never signalled".to_string(),
            })
    });
    let path = crate::attachments::manifest::AttachmentPath::new(
        "a.md",
        crate::attachments::manifest::AttachmentName::new("copy.txt").unwrap(),
    )
    .unwrap();
    let replaced = tokio::time::timeout(
        Duration::from_secs(60),
        Box::pin(ingest::stage_with_fault(
            &fx.ctx,
            &pinned,
            &path,
            ingest::Source::Bytes(bytes::Bytes::from_static(OTHER.as_bytes())),
            None,
            None,
            Some(fault),
        )),
    )
    .await
    .expect("the stager finishes: no deadlock");
    replaced.expect("the replacement completes");
    let unblocked = tokio::time::timeout(Duration::from_secs(60), purge)
        .await
        .expect("the purge finishes: no deadlock")
        .expect("joined")
        .expect("the purge completes");
    assert!(
        unblocked,
        "the purge never waited on the paused stager's locks"
    );

    match staged(&fx, "a.files/copy.txt").await {
        Manifest::Live { sha256, .. } => assert_eq!(sha256, digest_of(OTHER)),
        Manifest::Purged { .. } => panic!("the replacement must not end as a tombstone"),
    }
    assert_eq!(
        fx.count("attachment_blobs").await,
        1,
        "only OTHER's blob remains"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn more_paths_than_the_report_lists_are_counted_exactly_and_flagged_truncated() {
    use crate::attachments::purge::MAX_PATHS_LISTED;

    let fx = fixture(|_| {}).await;
    publish_file(&fx, "pic.txt", PIC).await;
    // MAX_PATHS_LISTED more distinct paths whose history names the digest, so
    // one more distinct path than the report can list.
    sqlx::query(
        "INSERT INTO revisions (catalog_id, path, revision, op, content, executable, actor, \
         message, created_at, attachment_manifest) \
         SELECT r.catalog_id, 'extra' || g || '.files/pic.txt', 1, 'create', r.content, \
                r.executable, r.actor, r.message, r.created_at, true \
         FROM revisions r, generate_series(1, $2::int) g WHERE r.path = $1 AND r.revision = 1",
    )
    .bind(PATH)
    .bind(i32::try_from(MAX_PATHS_LISTED).unwrap())
    .execute(&fx.pool())
    .await
    .expect("seed many paths");

    let report = Box::pin(purge_attachment(&fx.ctx, tool(PATH, &digest_of(PIC))))
        .await
        .expect("purge");

    assert_eq!(report.paths.len(), MAX_PATHS_LISTED, "the list is capped");
    assert_eq!(
        report.path_count,
        MAX_PATHS_LISTED as u64 + 1,
        "the count is exact"
    );
    assert!(report.truncated);
    assert_eq!(
        report.rewritten,
        MAX_PATHS_LISTED as u64 + 2,
        "revisions plus the document"
    );
    let details: serde_json::Value = sqlx::query_scalar(
        "SELECT details FROM catalog_audit_entries WHERE action = 'catalog.attachment_purged'",
    )
    .fetch_one(&fx.pool())
    .await
    .unwrap();
    assert_eq!(
        details["path_count"],
        MAX_PATHS_LISTED + 1,
        "the audit entry has the exact count"
    );
    assert_eq!(details["truncated"], true);
}
