//! Tests for the write path's attachment rules (plan Task 7, decisions P3 and
//! P9): the guard on `.files` paths, the owning-concept check, carrying
//! attachments with `delete_concept` and `move_concept`, `revert`'s history
//! check, the readiness transition and the staging boundary.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::future::BoxFuture;
use sqlx::PgPool;
use uuid::Uuid;

use crate::attachments::manifest::{Digest, Manifest};
use crate::attachments::readiness::{try_mark_ready, Readiness};
use crate::config::Config;
use crate::error::OkfError;
use crate::mcp::changesets::{publish, revert, PublishParams, RevertParams};
use crate::mcp::context::ToolContext;
use crate::mcp::testing::{app_with, changeset_row, open, writer, TestApp};
use crate::okf::ops::{AttachmentAuthority, OpOutcome};
use crate::okf::workspace::Workspace;
use crate::store::audit::Action;
use crate::store::catalogs;
use crate::store::changesets;
use crate::stores::StoreTx;
use crate::write::{apply, apply_staged, OpAudit, OpFn, Staged, StoreHook, WriteReport};

// The fixtures are shared with the integration tests, which reach the crate
// as `okf_mcp` (see `extern crate self` in `lib.rs`).
#[path = "../tests/support/attachments.rs"]
pub(crate) mod fixtures;

const NOTE: &str = "---\ntype: Note\ntitle: A\ndescription: A note.\n---\n# A\n";
const BOUND: Duration = Duration::from_secs(30);

fn live(seed: u8) -> Manifest {
    Manifest::Live {
        incarnation: Uuid::from_u128(u128::from(seed)),
        media_type: "image/png".to_string(),
        sha256: Digest::from_bytes([seed; 32]),
        size: 3,
        uploaded_by: "alice".to_string(),
    }
}

fn purged(seed: u8) -> Manifest {
    Manifest::Purged {
        media_type: "image/png".to_string(),
        purged: true,
        sha256: Digest::from_bytes([seed; 32]),
        size: 3,
    }
}

fn text_of(manifest: &Manifest) -> String {
    String::from_utf8(manifest.to_bytes().unwrap()).unwrap()
}

/// One catalog `pg` holding `a.md` and the given extra files.
async fn catalog_with(extra: &[(&str, &str)]) -> TestApp {
    let mut files = vec![("a.md", NOTE), ("AGENTS.md", "# Agents\n")];
    files.extend_from_slice(extra);
    app_with(&[("pg", &files)], Config::default()).await
}

/// The catalog's id and its store pool.
async fn ids(test: &TestApp) -> (i64, PgPool) {
    let state = test.app.catalog("pg").await.unwrap().unwrap();
    (
        state.id(),
        crate::db::store_pool(test.app.accounts().executor()),
    )
}

async fn make_ready(test: &TestApp) -> Readiness {
    let row = catalogs::row_by_name(test.app.accounts().executor(), "pg")
        .await
        .unwrap()
        .unwrap();
    try_mark_ready(&test.app, &row).await.unwrap()
}

async fn is_ready(test: &TestApp) -> bool {
    let (id, _) = ids(test).await;
    changesets::attachments_ready(test.app.main_db().await.executor(), id)
        .await
        .unwrap()
}

/// An outcome touching `paths` with `authority`.
fn outcome(paths: &[&str], authority: AttachmentAuthority) -> OpOutcome {
    OpOutcome {
        touched: paths.iter().map(ToString::to_string).collect(),
        message: "test".to_string(),
        attachment_authority: authority,
        ..OpOutcome::default()
    }
}

/// Writes `text` at `path` with `authority`, as an op would.
async fn write_as(
    ctx: &ToolContext,
    handle: &str,
    path: &'static str,
    text: String,
    authority: AttachmentAuthority,
) -> Result<WriteReport, OkfError> {
    apply(ctx, handle, None, move |ws, _| {
        ws.write_atomic(path, &text)?;
        Ok(outcome(&[path], authority))
    })
    .await
}

/// The changeset's entries as `(path, deleted, attachment_manifest)`.
async fn staged(test: &TestApp, handle: &str) -> Vec<(String, bool, bool)> {
    let row = changeset_row(test, handle).await;
    let (_, pool) = ids(test).await;
    sqlx::query_as(
        "SELECT path, content IS NULL, attachment_manifest FROM catalog.changeset_entries \
         WHERE changeset_id = $1 ORDER BY path",
    )
    .bind(row.id)
    .fetch_all(&pool)
    .await
    .unwrap()
}

fn invalid_path(error: &OkfError) -> &str {
    match error {
        OkfError::InvalidPath { reason, .. } => reason,
        other => panic!("expected InvalidPath, got {other:?}"),
    }
}

async fn publish_as(ctx: &ToolContext, handle: &str, message: &str) {
    publish(
        ctx,
        PublishParams {
            changeset: handle.to_string(),
            message: message.to_string(),
            override_lint: false,
        },
    )
    .await
    .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn edit_document_cannot_write_an_attachment_path() {
    let test = catalog_with(&[]).await;
    let (id, pool) = ids(&test).await;
    assert_eq!(make_ready(&test).await, Readiness::Ready);
    fixtures::seed_manifest(&pool, id, "a.files/x.png", &live(1)).await;
    let ctx = writer(&test, "writer-a", "pg").await;
    let handle = open(&ctx).await;

    // The op itself refuses a non-concept; a raw ordinary write is caught by the guard.
    let by_op = apply(&ctx, &handle, None, |ws, _| {
        crate::okf::ops::content::edit_document(ws, "a.files/x.png", "{", "[", false)
    })
    .await
    .unwrap_err();
    let raw = write_as(
        &ctx,
        &handle,
        "a.files/x.png",
        "plain".to_string(),
        AttachmentAuthority::None,
    )
    .await
    .unwrap_err();

    assert_eq!(by_op.kind(), "InvalidPath");
    assert!(
        invalid_path(&raw).contains("only the attachment tools"),
        "{raw}"
    );
    assert!(staged(&test, &handle).await.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn create_concept_refuses_a_files_directory() {
    let ready = crate::okf::workspace::MemWorkspace::from_files([("a.md", NOTE)])
        .with_attachments_ready(true);
    let not_ready = crate::okf::workspace::MemWorkspace::from_files([("a.md", NOTE)]);
    let frontmatter = serde_json::Map::from_iter([("type".to_string(), "Note".into())]);
    let new = |path| crate::okf::ops::content::NewConcept {
        path,
        frontmatter: &frontmatter,
        body: "# Body\n",
        index_summary: None,
        index_section: None,
        folder_summary: None,
    };
    let context = crate::okf::ops::OpContext {
        now: chrono::Utc::now(),
        by: "alice",
    };
    let create = |ws: &crate::okf::workspace::MemWorkspace, path| {
        crate::okf::ops::content::create_concept(ws, &context, &new(path))
    };

    let refused = create(&ready, "a.files/b.md").unwrap_err();
    let nested = create(&ready, "x/y.files/z/b.md").unwrap_err();
    let allowed = create(&ready, "b.md");
    // Unchanged where the catalog is not ready.
    let legacy = create(&not_ready, "a.files/b.md");

    assert_eq!(refused.kind(), "InvalidPath");
    assert_eq!(nested.kind(), "InvalidPath");
    assert!(allowed.is_ok());
    assert!(legacy.is_ok());
}

#[tokio::test(flavor = "multi_thread")]
async fn an_attachment_without_its_concept_is_refused() {
    let test = catalog_with(&[]).await;
    assert_eq!(make_ready(&test).await, Readiness::Ready);
    let ctx = writer(&test, "writer-a", "pg").await;
    let handle = open(&ctx).await;

    let orphan = write_as(
        &ctx,
        &handle,
        "gone.files/x.png",
        text_of(&live(1)),
        AttachmentAuthority::Attachment,
    )
    .await
    .unwrap_err();

    assert!(invalid_path(&orphan).contains("owning concept"), "{orphan}");
    assert!(staged(&test, &handle).await.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn attachment_ops_may_write_attachment_paths() {
    let test = catalog_with(&[]).await;
    assert_eq!(make_ready(&test).await, Readiness::Ready);
    let ctx = writer(&test, "writer-a", "pg").await;
    let handle = open(&ctx).await;

    write_as(
        &ctx,
        &handle,
        "a.files/x.png",
        text_of(&live(1)),
        AttachmentAuthority::Attachment,
    )
    .await
    .unwrap();
    write_as(
        &ctx,
        &handle,
        "a.md",
        format!("{NOTE}More.\n"),
        AttachmentAuthority::None,
    )
    .await
    .unwrap();

    // Only the attachment entry is marked as a manifest.
    assert_eq!(
        staged(&test, &handle).await,
        [
            ("a.files/x.png".to_string(), false, true),
            ("a.md".to_string(), false, false)
        ]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_nested_files_path_is_refused_to_ordinary_writes_in_a_ready_catalog() {
    let test = catalog_with(&[]).await;
    assert_eq!(make_ready(&test).await, Readiness::Ready);
    let ctx = writer(&test, "writer-a", "pg").await;
    let handle = open(&ctx).await;

    let sub = write_as(
        &ctx,
        &handle,
        "a.files/sub/notes.txt",
        "x".to_string(),
        AttachmentAuthority::None,
    )
    .await
    .unwrap_err();
    let inner = write_as(
        &ctx,
        &handle,
        "a.files/b.files/c.txt",
        "x".to_string(),
        AttachmentAuthority::None,
    )
    .await
    .unwrap_err();
    // Even the attachment tools cannot write a path that is not a direct child.
    let attached = write_as(
        &ctx,
        &handle,
        "a.files/sub/notes.txt",
        text_of(&live(1)),
        AttachmentAuthority::Attachment,
    )
    .await
    .unwrap_err();

    assert_eq!(sub.kind(), "InvalidPath");
    assert_eq!(inner.kind(), "InvalidPath");
    assert!(
        invalid_path(&attached).contains("directly in"),
        "{attached}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_ready_catalog_refuses_ordinary_files_writes_while_disabled() {
    // `Config::default()` has attachments disabled: readiness outlives that.
    let test = catalog_with(&[]).await;
    assert_eq!(make_ready(&test).await, Readiness::Ready);
    assert!(!test.app.config().attachments.enabled);
    let ctx = writer(&test, "writer-a", "pg").await;
    let handle = open(&ctx).await;

    let refused = write_as(
        &ctx,
        &handle,
        "a.files/notes.txt",
        "plain".to_string(),
        AttachmentAuthority::None,
    )
    .await
    .unwrap_err();

    assert_eq!(refused.kind(), "InvalidPath");
}

#[tokio::test(flavor = "multi_thread")]
async fn legacy_files_content_keeps_its_kind_and_stays_editable() {
    let inner = "---\ntype: Note\ntitle: Inner\ndescription: Inner.\n---\n# Inner\n";
    let test = catalog_with(&[("a.files/notes.txt", "legacy"), ("a.files/inner.md", inner)]).await;
    let (id, pool) = ids(&test).await;
    let ctx = writer(&test, "writer-a", "pg").await;
    let handle = open(&ctx).await;

    let kinds: Vec<Option<String>> = sqlx::query_scalar(
        "SELECT kind FROM catalog.documents WHERE catalog_id = $1 AND path LIKE 'a.files/%' \
         ORDER BY path",
    )
    .bind(id)
    .fetch_all(&pool)
    .await
    .unwrap();
    write_as(
        &ctx,
        &handle,
        "a.files/notes.txt",
        "edited".to_string(),
        AttachmentAuthority::None,
    )
    .await
    .unwrap();
    apply(&ctx, &handle, None, |ws, _| {
        crate::okf::ops::content::edit_document(
            ws,
            "a.files/inner.md",
            "# Inner",
            "# Edited",
            false,
        )
    })
    .await
    .unwrap();
    apply(&ctx, &handle, None, |ws, _| {
        crate::okf::ops::delete::delete_concept(ws, "a.files/inner.md")
    })
    .await
    .unwrap();

    // Not the `attachment` kind: that needs a ready catalog.
    assert!(kinds
        .iter()
        .all(|kind| kind.as_deref() != Some("attachment")));
    let entries: Vec<(String, bool)> = staged(&test, &handle)
        .await
        .into_iter()
        .map(|(path, deleted, _)| (path, deleted))
        .collect();
    assert!(entries.contains(&("a.files/notes.txt".to_string(), false)));
    assert!(entries.contains(&("a.files/inner.md".to_string(), true)));
}

#[tokio::test(flavor = "multi_thread")]
async fn deleting_a_concept_in_a_catalog_that_is_not_ready_touches_only_the_concept() {
    let test = catalog_with(&[("a.files/notes.txt", "legacy")]).await;
    let ctx = writer(&test, "writer-a", "pg").await;
    let handle = open(&ctx).await;

    apply(&ctx, &handle, None, |ws, _| {
        crate::okf::ops::delete::delete_concept(ws, "a.md")
    })
    .await
    .unwrap();

    let entries = staged(&test, &handle).await;
    assert_eq!(entries, [("a.md".to_string(), true, false)]);
}

#[tokio::test(flavor = "multi_thread")]
async fn delete_concept_with_attachments_passes_write_apply() {
    let test = catalog_with(&[]).await;
    let (id, pool) = ids(&test).await;
    assert_eq!(make_ready(&test).await, Readiness::Ready);
    fixtures::seed_manifest(&pool, id, "a.files/one.png", &live(1)).await;
    fixtures::seed_manifest(&pool, id, "a.files/two.png", &purged(2)).await;
    let ctx = writer(&test, "writer-a", "pg").await;
    let handle = open(&ctx).await;

    let report = apply(&ctx, &handle, None, |ws, _| {
        crate::okf::ops::delete::delete_concept(ws, "a.md")
    })
    .await
    .unwrap();

    assert_eq!(
        report.touched.iter().collect::<BTreeSet<_>>(),
        BTreeSet::from([
            &"/a.md".to_string(),
            &"/a.files/one.png".to_string(),
            &"/a.files/two.png".to_string()
        ])
    );
    let entries = staged(&test, &handle).await;
    assert!(
        entries.iter().all(|(_, deleted, _)| *deleted),
        "{entries:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_concept_cannot_be_removed_while_its_attachments_stay() {
    let test = catalog_with(&[]).await;
    let (id, pool) = ids(&test).await;
    assert_eq!(make_ready(&test).await, Readiness::Ready);
    fixtures::seed_manifest(&pool, id, "a.files/one.png", &live(1)).await;
    let ctx = writer(&test, "writer-a", "pg").await;
    let handle = open(&ctx).await;

    let refused = apply(&ctx, &handle, None, |ws, _| {
        ws.remove("a.md")?;
        Ok(outcome(&["a.md"], AttachmentAuthority::None))
    })
    .await
    .unwrap_err();

    assert!(
        invalid_path(&refused).contains("still has attachments"),
        "{refused}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn move_concept_with_attachments_passes_write_apply() {
    let test = catalog_with(&[
        ("index.md", "# PG\n\n# Sections\n\n* [A](/a.md) - a note\n"),
        ("log.md", "# Log\n"),
    ])
    .await;
    let (id, pool) = ids(&test).await;
    assert_eq!(make_ready(&test).await, Readiness::Ready);
    fixtures::seed_manifest(&pool, id, "a.files/one.png", &live(1)).await;
    let ctx = writer(&test, "writer-a", "pg").await;
    let handle = open(&ctx).await;

    apply(&ctx, &handle, None, |ws, _| {
        crate::okf::ops::moves::move_concept(ws, "a.md", "b.md", None)
    })
    .await
    .unwrap();

    let entries = staged(&test, &handle).await;
    let find = |path: &str| entries.iter().find(|entry| entry.0 == path).cloned();
    // The old path is a deletion; the new one carries the manifest bytes.
    assert_eq!(
        find("a.files/one.png"),
        Some(("a.files/one.png".into(), true, false))
    );
    assert_eq!(
        find("b.files/one.png"),
        Some(("b.files/one.png".into(), false, true))
    );
    assert_eq!(find("a.md").map(|entry| entry.1), Some(true));
    assert!(find("b.md").is_some());
}

/// Whether `revisions` marks `path`'s newest revision as an attachment manifest.
async fn revision_flag(pool: &PgPool, id: i64, path: &str) -> Option<bool> {
    sqlx::query_scalar(
        "SELECT attachment_manifest FROM catalog.revisions \
         WHERE catalog_id = $1 AND path = $2 ORDER BY revision DESC LIMIT 1",
    )
    .bind(id)
    .bind(path)
    .fetch_optional(pool)
    .await
    .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn publishing_a_moved_manifest_flags_its_revision() {
    let test = catalog_with(&[
        ("index.md", "# PG\n\n# Sections\n\n* [A](/a.md) - a note\n"),
        ("log.md", "# Log\n"),
    ])
    .await;
    let (id, pool) = ids(&test).await;
    assert_eq!(make_ready(&test).await, Readiness::Ready);
    fixtures::seed_manifest(&pool, id, "a.files/one.png", &live(1)).await;
    let ctx = writer(&test, "writer-a", "pg").await;
    let handle = open(&ctx).await;
    apply(&ctx, &handle, None, |ws, _| {
        crate::okf::ops::moves::move_concept(ws, "a.md", "b.md", None)
    })
    .await
    .unwrap();

    publish_as(&ctx, &handle, "move with attachments").await;

    // The flagged entry's revision is a manifest; the concept's is not; the
    // deletion at the old path carries no manifest bytes.
    assert_eq!(
        revision_flag(&pool, id, "b.files/one.png").await,
        Some(true)
    );
    assert_eq!(revision_flag(&pool, id, "b.md").await, Some(false));
    assert_eq!(
        revision_flag(&pool, id, "a.files/one.png").await,
        Some(false)
    );
    let kind: String = sqlx::query_scalar(
        "SELECT kind FROM catalog.documents WHERE catalog_id = $1 AND path = 'b.files/one.png'",
    )
    .bind(id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(kind, "attachment");
}

#[tokio::test(flavor = "multi_thread")]
async fn move_concept_refuses_a_target_in_a_files_directory() {
    let test = catalog_with(&[]).await;
    assert_eq!(make_ready(&test).await, Readiness::Ready);
    let ctx = writer(&test, "writer-a", "pg").await;
    let handle = open(&ctx).await;

    let refused = apply(&ctx, &handle, None, |ws, _| {
        crate::okf::ops::moves::move_concept(ws, "a.md", "x.files/b.md", None)
    })
    .await
    .unwrap_err();

    assert_eq!(refused.kind(), "InvalidPath");
}

fn revert_params(path: &str, revision: i32, handle: &str) -> RevertParams {
    RevertParams {
        path: path.to_string(),
        revision,
        expected_revision: None,
        changeset: handle.to_string(),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn revert_restores_an_attachment_revision() {
    let test = catalog_with(&[]).await;
    let (id, pool) = ids(&test).await;
    assert_eq!(make_ready(&test).await, Readiness::Ready);
    let first = live(1);
    fixtures::seed_manifest(&pool, id, "a.files/x.png", &first).await;
    fixtures::seed_manifest(&pool, id, "a.files/x.png", &live(2)).await;
    let ctx = writer(&test, "writer-a", "pg").await;
    let handle = open(&ctx).await;

    revert(&ctx, revert_params("/a.files/x.png", 1, &handle))
        .await
        .unwrap();

    let row = changeset_row(&test, &handle).await;
    let entries = changesets::entries(test.app.main_db().await.executor(), row.id)
        .await
        .unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(
        entries[0].content.as_deref(),
        Some(first.to_bytes().unwrap().as_slice())
    );
    // The restored manifest stays a flagged one.
    assert!(staged(&test, &handle).await[0].2);
}

#[tokio::test(flavor = "multi_thread")]
async fn revert_restores_a_purged_tombstone() {
    let test = catalog_with(&[]).await;
    let (id, pool) = ids(&test).await;
    assert_eq!(make_ready(&test).await, Readiness::Ready);
    fixtures::seed_manifest(&pool, id, "a.files/x.png", &live(1)).await;
    let tombstone = purged(1);
    fixtures::seed_manifest(&pool, id, "a.files/x.png", &tombstone).await;
    fixtures::seed_manifest(&pool, id, "a.files/x.png", &live(3)).await;
    let ctx = writer(&test, "writer-a", "pg").await;
    let handle = open(&ctx).await;

    revert(&ctx, revert_params("/a.files/x.png", 2, &handle))
        .await
        .unwrap();

    let row = changeset_row(&test, &handle).await;
    let entries = changesets::entries(test.app.main_db().await.executor(), row.id)
        .await
        .unwrap();
    assert_eq!(
        entries[0].content.as_deref(),
        Some(tombstone.to_bytes().unwrap().as_slice())
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn revert_authority_refuses_content_not_in_history() {
    let test = catalog_with(&[]).await;
    let (id, pool) = ids(&test).await;
    assert_eq!(make_ready(&test).await, Readiness::Ready);
    let known = live(1);
    fixtures::seed_manifest(&pool, id, "a.files/x.png", &known).await;
    let ctx = writer(&test, "writer-a", "pg").await;
    let handle = open(&ctx).await;

    let forged = write_as(
        &ctx,
        &handle,
        "a.files/x.png",
        text_of(&live(9)),
        AttachmentAuthority::HistoryRevert,
    )
    .await
    .unwrap_err();
    let remembered = write_as(
        &ctx,
        &handle,
        "a.files/x.png",
        text_of(&known),
        AttachmentAuthority::HistoryRevert,
    )
    .await;
    let deleted = apply(&ctx, &handle, None, |ws, _| {
        ws.remove("a.files/x.png")?;
        Ok(outcome(
            &["a.files/x.png"],
            AttachmentAuthority::HistoryRevert,
        ))
    })
    .await;

    assert!(invalid_path(&forged).contains("no revision"), "{forged}");
    assert!(remembered.is_ok());
    assert!(deleted.is_ok());
}

/// Moves a legacy `.files` file out in a published change, so a legacy
/// revision exists beside no live `.files` path.
async fn publish_legacy_removal(ctx: &ToolContext, path: &'static str) {
    let handle = open(ctx).await;
    apply(ctx, &handle, None, move |ws, _| {
        ws.remove(path)?;
        Ok(outcome(&[path], AttachmentAuthority::None))
    })
    .await
    .unwrap();
    publish_as(ctx, &handle, "remove legacy").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_legacy_revision_cannot_be_reverted_into_a_ready_catalog() {
    let test = catalog_with(&[("a.files/notes.txt", "legacy")]).await;
    let ctx = writer(&test, "writer-a", "pg").await;
    publish_legacy_removal(&ctx, "a.files/notes.txt").await;
    assert_eq!(make_ready(&test).await, Readiness::Ready);
    let handle = open(&ctx).await;

    let refused = revert(&ctx, revert_params("/a.files/notes.txt", 1, &handle))
        .await
        .unwrap_err();

    let message = invalid_path(&refused);
    assert!(message.contains("revision 1"), "{message}");
    assert!(staged(&test, &handle).await.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_legacy_revision_published_while_readiness_waits_cannot_be_reverted() {
    // The catalog advisory lock makes a publish and the transition strictly
    // ordered, so the two interleavings are a publish before the transition
    // (this test) and after it (Task 9's). What must hold is that a legacy
    // revision is never restored whatever its time against `attachments_ready_at`:
    // the readiness time is put before the legacy revision's.
    let test = catalog_with(&[("a.files/notes.txt", "legacy")]).await;
    let (id, pool) = ids(&test).await;
    let ctx = writer(&test, "writer-a", "pg").await;
    publish_legacy_removal(&ctx, "a.files/notes.txt").await;
    assert_eq!(make_ready(&test).await, Readiness::Ready);
    sqlx::query(
        "UPDATE catalog.catalog_state SET attachments_ready_at = now() - interval '1 day' \
         WHERE id = $1",
    )
    .bind(id)
    .execute(&pool)
    .await
    .unwrap();
    let handle = open(&ctx).await;

    let refused = revert(&ctx, revert_params("/a.files/notes.txt", 1, &handle))
        .await
        .unwrap_err();

    assert_eq!(refused.kind(), "InvalidPath");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_revert_to_a_flagged_manifest_revision_succeeds_whatever_its_timestamp() {
    let test = catalog_with(&[]).await;
    let (id, pool) = ids(&test).await;
    assert_eq!(make_ready(&test).await, Readiness::Ready);
    fixtures::seed_manifest(&pool, id, "a.files/x.png", &live(1)).await;
    fixtures::seed_manifest(&pool, id, "a.files/x.png", &live(2)).await;
    // The readiness time is after the revision's, and then before it.
    let ctx = writer(&test, "writer-a", "pg").await;
    for later in [true, false] {
        let shift = if later {
            sqlx::query(
                "UPDATE catalog.catalog_state SET attachments_ready_at = now() + interval '1 day' \
                 WHERE id = $1",
            )
        } else {
            sqlx::query(
                "UPDATE catalog.catalog_state SET attachments_ready_at = now() - interval '1 day' \
                 WHERE id = $1",
            )
        };
        shift.bind(id).execute(&pool).await.unwrap();
        let handle = open(&ctx).await;

        let reverted = revert(&ctx, revert_params("/a.files/x.png", 1, &handle)).await;

        assert!(reverted.is_ok(), "ready later: {later}: {reverted:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn try_mark_ready_names_the_blocking_paths() {
    let test = catalog_with(&[("x.files/notes.txt", "legacy")]).await;
    let ctx = writer(&test, "writer-a", "pg").await;
    let handle = open(&ctx).await;
    write_as(
        &ctx,
        &handle,
        "y.files/z.txt",
        "staged".to_string(),
        AttachmentAuthority::None,
    )
    .await
    .unwrap();

    let blocked = make_ready(&test).await;
    assert_eq!(
        blocked,
        Readiness::Blocked {
            paths: vec!["x.files/notes.txt".to_string(), "y.files/z.txt".to_string()]
        }
    );
    assert!(!is_ready(&test).await);

    // Discard the staged entry and publish the removal: nothing blocks now.
    crate::mcp::changesets::discard(
        &ctx,
        crate::mcp::changesets::DiscardParams {
            paths: None,
            changeset: handle.clone(),
        },
    )
    .await
    .unwrap();
    publish_legacy_removal(&ctx, "x.files/notes.txt").await;
    assert_eq!(make_ready(&test).await, Readiness::Ready);
    assert!(is_ready(&test).await);
    // Once ready, always ready.
    assert_eq!(make_ready(&test).await, Readiness::Ready);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_catalog_created_while_enabled_is_ready() {
    let db = crate::db::test_db().await;
    let settings = crate::stores::PoolSettings::from_config(&Config::default());
    let team = crate::db::TEST_TEAM;
    let display_name = crate::labels::DisplayName::default();
    let new = |name| catalogs::NewCatalog {
        name,
        display_name: &display_name,
        description: "",
        owner_team: team,
    };
    let enabled =
        crate::stores::Stores::new(db.pool.clone(), settings).with_attachments_enabled(true);
    let disabled = crate::stores::Stores::new(db.pool.clone(), settings);
    let actor = crate::store::audit::AuditActor::cli();

    let on = catalogs::create_in(&enabled, &new("on"), &actor, chrono::Utc::now())
        .await
        .unwrap();
    let off = catalogs::create_in(&disabled, &new("off"), &actor, chrono::Utc::now())
        .await
        .unwrap();

    let store = enabled
        .get(&crate::stores::StoreName::main())
        .await
        .unwrap();
    let ready = |id| changesets::attachments_ready(store.executor(), id);
    assert!(ready(on.id).await.unwrap());
    assert!(!ready(off.id).await.unwrap());
}

/// A hook returning `value`, after `before` ran on the transaction.
fn hook<T: Send + 'static>(
    run: impl for<'c> FnOnce(&'c mut StoreTx) -> BoxFuture<'c, Result<T, OkfError>> + Send + 'static,
) -> StoreHook<T> {
    Box::new(run)
}

#[tokio::test(flavor = "multi_thread")]
async fn the_store_hook_runs_before_any_entry_upsert() {
    let test = catalog_with(&[]).await;
    let ctx = writer(&test, "writer-a", "pg").await;
    let handle = open(&ctx).await;
    write_as(
        &ctx,
        &handle,
        "a.md",
        format!("{NOTE}First.\n"),
        AttachmentAuthority::None,
    )
    .await
    .unwrap();
    let row = changeset_row(&test, &handle).await;
    let seen = Arc::new(Mutex::new(None));
    let seen_by_hook = Arc::clone(&seen);
    let staged_work = Staged::<()> {
        hook: Some(hook(move |tx: &mut StoreTx| {
            Box::pin(async move {
                let content: Option<Vec<u8>> = sqlx::query_scalar(
                    "SELECT content FROM changeset_entries WHERE changeset_id = $1 AND path = 'a.md'",
                )
                .bind(row.id)
                .fetch_one(&mut *tx)
                .await?;
                *seen_by_hook.lock().unwrap() = content;
                Ok(())
            })
        })),
        op: Box::new(|_| {
            Box::new(
                |ws: &crate::okf::workspace::MemWorkspace, _: &crate::okf::ops::OpContext<'_>| {
                    ws.write_atomic("a.md", &format!("{NOTE}Second.\n"))?;
                    Ok(outcome(&["a.md"], AttachmentAuthority::None))
                },
            ) as OpFn
        }),
    };

    apply_staged(&ctx, &handle, None, None, staged_work)
        .await
        .unwrap();

    let before = seen.lock().unwrap().clone().expect("the hook ran");
    assert_eq!(before, format!("{NOTE}First.\n").into_bytes());
    let after = changesets::entries(test.app.main_db().await.executor(), row.id)
        .await
        .unwrap();
    assert_eq!(
        after[0].content,
        Some(format!("{NOTE}Second.\n").into_bytes())
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_op_builder_receives_the_hook_value() {
    let test = catalog_with(&[]).await;
    let ctx = writer(&test, "writer-a", "pg").await;
    let handle = open(&ctx).await;
    let with_hook = Staged::<String> {
        hook: Some(hook(|_| {
            Box::pin(async { Ok("from the hook".to_string()) })
        })),
        op: Box::new(|value| {
            let text = format!("{NOTE}{}\n", value.expect("the hook's value"));
            Box::new(
                move |ws: &crate::okf::workspace::MemWorkspace,
                      _: &crate::okf::ops::OpContext<'_>| {
                    ws.write_atomic("a.md", &text)?;
                    Ok(outcome(&["a.md"], AttachmentAuthority::None))
                },
            ) as OpFn
        }),
    };
    let without_hook = Staged::<String> {
        hook: None,
        op: Box::new(|value| {
            assert!(value.is_none());
            Box::new(
                |_: &crate::okf::workspace::MemWorkspace, _: &crate::okf::ops::OpContext<'_>| {
                    Ok(OpOutcome::unchanged("nothing".to_string()))
                },
            ) as OpFn
        }),
    };

    apply_staged(&ctx, &handle, None, None, with_hook)
        .await
        .unwrap();
    apply_staged(&ctx, &handle, None, None, without_hook)
        .await
        .unwrap();

    let row = changeset_row(&test, &handle).await;
    let entries = changesets::entries(test.app.main_db().await.executor(), row.id)
        .await
        .unwrap();
    assert_eq!(
        entries[0].content,
        Some(format!("{NOTE}from the hook\n").into_bytes())
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failing_store_hook_rolls_back_the_entries_and_audit() {
    let test = catalog_with(&[]).await;
    let (id, pool) = ids(&test).await;
    let ctx = writer(&test, "writer-a", "pg").await;
    let handle = open(&ctx).await;
    let audited_before = crate::store::audit::testing::entries(
        test.app.accounts().executor(),
        Action::CatalogReverted.as_str(),
    )
    .await
    .len();
    let failing = Staged::<()> {
        hook: Some(hook(move |tx: &mut StoreTx| {
            Box::pin(async move {
                sqlx::query("UPDATE catalog_state SET generation = generation + 100 WHERE id = $1")
                    .bind(id)
                    .execute(&mut *tx)
                    .await?;
                Err(OkfError::Refused {
                    reason: "the hook failed".to_string(),
                })
            })
        })),
        op: Box::new(|_| {
            Box::new(
                |ws: &crate::okf::workspace::MemWorkspace, _: &crate::okf::ops::OpContext<'_>| {
                    ws.write_atomic("a.md", &format!("{NOTE}More.\n"))?;
                    Ok(outcome(&["a.md"], AttachmentAuthority::None))
                },
            ) as OpFn
        }),
    };
    let generation: i64 =
        sqlx::query_scalar("SELECT generation FROM catalog.catalog_state WHERE id = $1")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap();
    let audit = OpAudit {
        action: Action::CatalogReverted,
        details: serde_json::Map::new(),
    };

    let error = apply_staged(&ctx, &handle, None, Some(audit), failing)
        .await
        .unwrap_err();

    assert_eq!(error.kind(), "Refused");
    assert!(staged(&test, &handle).await.is_empty());
    let after: i64 =
        sqlx::query_scalar("SELECT generation FROM catalog.catalog_state WHERE id = $1")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(after, generation);
    let audited_after = crate::store::audit::testing::entries(
        test.app.accounts().executor(),
        Action::CatalogReverted.as_str(),
    )
    .await
    .len();
    assert_eq!(audited_after, audited_before);
}

/// Order A of the race: an ordinary write holds the catalog row `FOR KEY SHARE`
/// (having read "not ready") while the transition starts. The transition
/// waits, then finds the staged `.files` entry and leaves the catalog not
/// ready: never ready with plain text staged.
#[tokio::test(flavor = "multi_thread")]
async fn a_legacy_write_racing_the_readiness_transition() {
    let test = catalog_with(&[]).await;
    let (_, _) = ids(&test).await;
    let ctx = writer(&test, "writer-a", "pg").await;
    let handle = open(&ctx).await;
    let row = catalogs::row_by_name(test.app.accounts().executor(), "pg")
        .await
        .unwrap()
        .unwrap();
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<()>();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
    let holding = Staged::<()> {
        hook: Some(hook(move |_| {
            Box::pin(async move {
                let _ = entered_tx.send(());
                let _ = release_rx.await;
                Ok(())
            })
        })),
        op: Box::new(|_| {
            Box::new(
                |ws: &crate::okf::workspace::MemWorkspace, _: &crate::okf::ops::OpContext<'_>| {
                    ws.write_atomic("a.files/notes.txt", "plain")?;
                    Ok(outcome(&["a.files/notes.txt"], AttachmentAuthority::None))
                },
            ) as OpFn
        }),
    };
    let write = apply_staged(&ctx, &handle, None, None, holding);
    let transition = async {
        entered_rx.await.unwrap();
        let pool = test.app.accounts().executor().clone();
        let (readiness, ()) = tokio::join!(try_mark_ready(&test.app, &row), async {
            crate::store::catalogs::tests::until_a_lock_is_awaited(&pool).await;
            release_tx.send(()).unwrap();
        });
        readiness
    };

    let (written, readiness) =
        tokio::time::timeout(BOUND, async { tokio::join!(write, transition) })
            .await
            .expect("neither side may wait forever");

    written.unwrap();
    assert_eq!(
        readiness.unwrap(),
        Readiness::Blocked {
            paths: vec!["a.files/notes.txt".to_string()]
        }
    );
    assert!(!is_ready(&test).await);
    assert_eq!(staged(&test, &handle).await.len(), 1);
}

/// Order B: the transition commits first, so the ordinary write reads "ready"
/// under its lock and is refused; nothing is staged.
#[tokio::test(flavor = "multi_thread")]
async fn a_legacy_write_after_the_readiness_transition_is_refused() {
    let test = catalog_with(&[]).await;
    let ctx = writer(&test, "writer-a", "pg").await;
    let handle = open(&ctx).await;
    assert_eq!(make_ready(&test).await, Readiness::Ready);

    let refused = tokio::time::timeout(
        BOUND,
        write_as(
            &ctx,
            &handle,
            "a.files/notes.txt",
            "plain".to_string(),
            AttachmentAuthority::None,
        ),
    )
    .await
    .expect("the write must not wait")
    .unwrap_err();

    assert_eq!(refused.kind(), "InvalidPath");
    assert!(staged(&test, &handle).await.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn an_open_entry_that_only_deletes_a_files_path_does_not_block_readiness() {
    let test = catalog_with(&[]).await;
    let (_, pool) = ids(&test).await;
    let ctx = writer(&test, "writer-a", "pg").await;
    let handle = open(&ctx).await;
    let row = changeset_row(&test, &handle).await;
    sqlx::query(
        "INSERT INTO catalog.changeset_entries (changeset_id, path, base_revision, content, \
         executable, replay) VALUES ($1, 'q.files/gone.txt', NULL, NULL, false, NULL)",
    )
    .bind(row.id)
    .execute(&pool)
    .await
    .unwrap();

    assert_eq!(make_ready(&test).await, Readiness::Ready);
}

#[test]
fn delete_and_move_grant_attachment_authority_only_when_there_are_attachments() {
    use crate::okf::workspace::MemWorkspace;
    let bare = || MemWorkspace::from_files([("a.md", NOTE)]).with_attachments_ready(true);
    let with_files = || {
        MemWorkspace::from_files([("a.md", NOTE), ("a.files/x.png", "{}")])
            .with_attachments_ready(true)
    };

    let deleted_bare = crate::okf::ops::delete::delete_concept(&bare(), "a.md").unwrap();
    let moved_bare = crate::okf::ops::moves::move_concept(&bare(), "a.md", "b.md", None).unwrap();
    let deleted = crate::okf::ops::delete::delete_concept(&with_files(), "a.md").unwrap();
    let moved = crate::okf::ops::moves::move_concept(&with_files(), "a.md", "b.md", None).unwrap();

    assert_eq!(deleted_bare.attachment_authority, AttachmentAuthority::None);
    assert_eq!(moved_bare.attachment_authority, AttachmentAuthority::None);
    assert_eq!(
        deleted.attachment_authority,
        AttachmentAuthority::Attachment
    );
    assert_eq!(moved.attachment_authority, AttachmentAuthority::Attachment);
}
