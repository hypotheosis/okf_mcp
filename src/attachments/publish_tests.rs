//! The publish-time attachment checks (plan Task 9, issue #1377): the quota
//! re-check, the purged-manifest tombstone, the owning-concept rule and the
//! published mark. The sweep's tests are in `sweep_tests.rs`.

use bytes::Bytes;

use crate::attachments::ingest::{self, Source};
use crate::attachments::manifest::{AttachmentName, AttachmentPath, Manifest};
use crate::attachments::testing::{fixture, Fixture};
use crate::error::OkfError;
use crate::mcp::changesets::{publish, PublishParams};
use crate::store::audit::AuditActor;
use crate::store::catalogs;

/// Stages `bytes` as `a.files/<name>` in the fixture's changeset.
pub(super) async fn stage(fx: &Fixture, name: &str, bytes: &[u8]) {
    stage_in(fx, &fx.handle, name, bytes).await;
}

/// Stages `bytes` as `a.files/<name>` in the changeset `handle`.
pub(super) async fn stage_in(fx: &Fixture, handle: &str, name: &str, bytes: &[u8]) {
    // Boxed: ingest's future is large, and a test holds several of them on a
    // small thread stack.
    Box::pin(async move {
        let pinned = fx
            .ctx
            .changeset(handle, crate::store::keys::Access::Write)
            .await
            .unwrap();
        let path = AttachmentPath::new("a.md", AttachmentName::new(name).unwrap()).unwrap();
        ingest::stage(
            &fx.ctx,
            &pinned,
            &path,
            Source::Bytes(Bytes::copy_from_slice(bytes)),
            None,
            None,
        )
        .await
        .unwrap();
    })
    .await;
}

/// Publishes the fixture's changeset.
pub(super) async fn publish_it(
    fx: &Fixture,
) -> Result<crate::mcp::changesets::Published, OkfError> {
    publish(
        &fx.ctx,
        PublishParams {
            changeset: fx.handle.clone(),
            message: "attach".to_string(),
            override_lint: false,
        },
    )
    .await
}

/// `published_at IS NOT NULL` for every blob row, in digest order.
async fn published_flags(fx: &Fixture) -> Vec<bool> {
    sqlx::query_scalar("SELECT published_at IS NOT NULL FROM attachment_blobs ORDER BY sha256")
        .fetch_all(&fx.pool())
        .await
        .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn publish_marks_the_digests_published_and_flags_the_revision() {
    let fx = fixture(|_| {}).await;
    stage(&fx, "notes.txt", b"hello attachments\n").await;
    assert_eq!(published_flags(&fx).await, [false]);

    publish_it(&fx).await.unwrap();

    assert_eq!(published_flags(&fx).await, [true]);
    let flagged: Vec<(String, bool)> = sqlx::query_as(
        "SELECT path, attachment_manifest FROM revisions WHERE path LIKE 'a.files/%'",
    )
    .fetch_all(&fx.pool())
    .await
    .unwrap();
    assert_eq!(flagged, [("a.files/notes.txt".to_string(), true)]);
    let kind: String =
        sqlx::query_scalar("SELECT kind FROM documents WHERE path = 'a.files/notes.txt'")
            .fetch_one(&fx.pool())
            .await
            .unwrap();
    assert_eq!(kind, "attachment");
}

#[tokio::test(flavor = "multi_thread")]
async fn publish_refuses_a_catalog_past_its_quota_and_changes_nothing() {
    let fx = fixture(|_| {}).await;
    stage(&fx, "notes.txt", b"hello attachments\n").await;
    // Staging passed under the default quota; the admin lowers it before publish.
    catalogs::set_attachment_quota(
        fx.test.app.accounts().executor(),
        "pg",
        Some(5),
        &AuditActor::cli(),
        chrono::Utc::now(),
    )
    .await
    .unwrap();

    let error = publish_it(&fx).await.unwrap_err();

    assert_eq!(error.kind(), "AttachmentQuotaExceeded");
    assert_eq!(published_flags(&fx).await, [false]);
    let documents: i64 =
        sqlx::query_scalar("SELECT count(*) FROM documents WHERE path LIKE 'a.files/%'")
            .fetch_one(&fx.pool())
            .await
            .unwrap();
    assert_eq!(documents, 0);
    // The changeset stays open with its entry: the admin can raise the quota and retry.
    assert_eq!(fx.entries().await.len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn publish_counts_a_digest_once_across_manifests() {
    let fx = fixture(|_| {}).await;
    stage(&fx, "one.txt", b"same bytes").await;
    stage(&fx, "two.txt", b"same bytes").await;
    // Exactly the size of the bytes: two manifests of one digest fit.
    catalogs::set_attachment_quota(
        fx.test.app.accounts().executor(),
        "pg",
        Some(10),
        &AuditActor::cli(),
        chrono::Utc::now(),
    )
    .await
    .unwrap();

    publish_it(&fx).await.unwrap();

    assert_eq!(published_flags(&fx).await, [true]);
}

#[tokio::test(flavor = "multi_thread")]
async fn publish_tombstones_a_manifest_whose_bytes_were_purged() {
    let fx = fixture(|_| {}).await;
    stage(&fx, "notes.txt", b"hello attachments\n").await;
    // A purge after staging deletes the blob row (its text with it).
    sqlx::query("DELETE FROM attachment_blobs")
        .execute(&fx.pool())
        .await
        .unwrap();

    let published = publish_it(&fx).await.unwrap();

    let content: Vec<u8> =
        sqlx::query_scalar("SELECT content FROM documents WHERE path = 'a.files/notes.txt'")
            .fetch_one(&fx.pool())
            .await
            .unwrap();
    assert!(matches!(
        Manifest::from_bytes(&content).unwrap(),
        Manifest::Purged { .. }
    ));
    assert!(
        published
            .report
            .warnings
            .iter()
            .any(|finding| finding.rule == "attachment-purged"
                && finding.file == "a.files/notes.txt"),
        "the tombstone is reported: {:?}",
        published.report.warnings
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn publish_tombstones_a_manifest_of_another_incarnation() {
    let fx = fixture(|_| {}).await;
    stage(&fx, "notes.txt", b"hello attachments\n").await;
    // The bytes were purged and uploaded again: same digest, new incarnation.
    sqlx::query("UPDATE attachment_blobs SET incarnation = gen_random_uuid()")
        .execute(&fx.pool())
        .await
        .unwrap();

    publish_it(&fx).await.unwrap();

    let content: Vec<u8> =
        sqlx::query_scalar("SELECT content FROM documents WHERE path = 'a.files/notes.txt'")
            .fetch_one(&fx.pool())
            .await
            .unwrap();
    assert!(matches!(
        Manifest::from_bytes(&content).unwrap(),
        Manifest::Purged { .. }
    ));
    // The newer bytes are not published by a tombstone.
    assert_eq!(published_flags(&fx).await, [false]);
}

#[tokio::test(flavor = "multi_thread")]
async fn publish_refuses_an_attachment_whose_concept_is_deleted_by_another_changeset() {
    let fx = fixture(|_| {}).await;
    stage(&fx, "notes.txt", b"hello attachments\n").await;
    // A second changeset deletes the concept and publishes first.
    let other = crate::mcp::testing::open(&fx.ctx).await;
    crate::write::apply(&fx.ctx, &other, None, |ws, _| {
        crate::okf::ops::delete::delete_concept(ws, "a.md")
    })
    .await
    .unwrap();
    publish(
        &fx.ctx,
        PublishParams {
            changeset: other,
            message: "delete".to_string(),
            override_lint: false,
        },
    )
    .await
    .unwrap();

    let error = publish_it(&fx).await.unwrap_err();

    assert_eq!(error.kind(), "Refused");
    assert!(
        error.to_string().contains("/a.md"),
        "names the missing concept: {error}"
    );
    assert_eq!(published_flags(&fx).await, [false]);
}

#[tokio::test(flavor = "multi_thread")]
async fn publish_without_attachments_is_unchanged_in_a_ready_catalog() {
    let fx = fixture(|_| {}).await;
    crate::write::apply(&fx.ctx, &fx.handle, None, |ws, _| {
        crate::okf::ops::content::edit_document(ws, "a.md", "# A", "# A\n\nMore.", false)
    })
    .await
    .unwrap();

    let published = publish_it(&fx).await.unwrap();

    assert!(published
        .report
        .warnings
        .iter()
        .all(|finding| finding.rule != "attachment-purged"));
    let flagged: i64 =
        sqlx::query_scalar("SELECT count(*) FROM revisions WHERE attachment_manifest")
            .fetch_one(&fx.pool())
            .await
            .unwrap();
    assert_eq!(flagged, 0);
}

/// Publishes the changeset `handle` names.
async fn publish_handle(
    fx: &Fixture,
    handle: &str,
) -> Result<crate::mcp::changesets::Published, OkfError> {
    publish(
        &fx.ctx,
        PublishParams {
            changeset: handle.to_string(),
            message: "publish".to_string(),
            override_lint: false,
        },
    )
    .await
}

#[tokio::test(flavor = "multi_thread")]
async fn two_changesets_cannot_exceed_the_quota_together() {
    let fx = fixture(|_| {}).await;
    let second = crate::mcp::testing::open(&fx.ctx).await;
    stage_in(&fx, &fx.handle, "one.txt", b"first bytes").await;
    stage_in(&fx, &second, "two.txt", b"other bytes").await;
    // Each changeset fits alone (11 of 15 bytes); both do not.
    catalogs::set_attachment_quota(
        fx.test.app.accounts().executor(),
        "pg",
        Some(15),
        &AuditActor::cli(),
        chrono::Utc::now(),
    )
    .await
    .unwrap();

    publish_it(&fx).await.unwrap();
    let refused = publish_handle(&fx, &second).await.unwrap_err();

    assert_eq!(refused.kind(), "AttachmentQuotaExceeded");
    assert_eq!(published_flags(&fx).await.iter().filter(|p| **p).count(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn publish_refuses_an_attachment_whose_concept_another_changeset_moved() {
    let fx = crate::attachments::testing::fixture_with(
        &[
            ("index.md", "# PG\n\n# Sections\n\n* [A](/a.md) - a note\n"),
            ("log.md", "# Log\n"),
        ],
        |_| {},
    )
    .await;
    stage(&fx, "notes.txt", b"hello attachments\n").await;
    let mover = crate::mcp::testing::open(&fx.ctx).await;
    crate::write::apply(&fx.ctx, &mover, None, |ws, _| {
        crate::okf::ops::moves::move_concept(ws, "a.md", "b.md", None)
    })
    .await
    .unwrap();
    publish_handle(&fx, &mover).await.unwrap();

    let error = publish_it(&fx).await.unwrap_err();

    assert_eq!(error.kind(), "Refused");
    assert!(error.to_string().contains("/a.md"), "{error}");
    assert_eq!(published_flags(&fx).await, [false]);
}

#[tokio::test(flavor = "multi_thread")]
async fn duplicate_uploads_both_publish_live() {
    let fx = fixture(|_| {}).await;
    stage(&fx, "one.txt", b"same bytes").await;
    stage(&fx, "two.txt", b"same bytes").await;

    let published = publish_it(&fx).await.unwrap();

    let contents: Vec<Vec<u8>> = sqlx::query_scalar(
        "SELECT content FROM documents WHERE path LIKE 'a.files/%' ORDER BY path",
    )
    .fetch_all(&fx.pool())
    .await
    .unwrap();
    assert_eq!(contents.len(), 2);
    for content in contents {
        assert!(matches!(
            Manifest::from_bytes(&content).unwrap(),
            Manifest::Live { .. }
        ));
    }
    assert!(published
        .report
        .warnings
        .iter()
        .all(|finding| finding.rule != "attachment-purged"));
}

#[tokio::test(flavor = "multi_thread")]
async fn moving_the_legacy_content_out_makes_the_catalog_ready_at_publish() {
    let fx = crate::attachments::testing::fixture_with(
        &[("a.files/legacy.txt", "plain legacy text\n")],
        |_| {},
    )
    .await;
    let ready = || async {
        sqlx::query_scalar::<_, bool>(
            "SELECT attachments_ready_at IS NOT NULL FROM catalog_state WHERE id = $1",
        )
        .bind(fx.catalog_id().await)
        .fetch_one(&fx.pool())
        .await
        .unwrap()
    };
    assert!(!ready().await, "the legacy file blocks readiness");
    crate::write::apply(&fx.ctx, &fx.handle, None, |ws, _| {
        ws.remove("a.files/legacy.txt")?;
        Ok(crate::okf::ops::OpOutcome {
            touched: vec!["a.files/legacy.txt".to_string()],
            message: "remove the legacy file".to_string(),
            ..crate::okf::ops::OpOutcome::default()
        })
    })
    .await
    .unwrap();

    publish_it(&fx).await.unwrap();

    assert!(ready().await, "the publish marked the catalog ready");
}
