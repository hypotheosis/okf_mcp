//! The attachment sweep and catalog-object removal (plan Task 9, issue #1377).

use std::time::Duration;

use bytes::Bytes;
use chrono::Utc;

use crate::attachments::ingest::{self, Source};
use crate::attachments::manifest::{AttachmentName, AttachmentPath};
use crate::attachments::publish_tests::{publish_it, stage};
use crate::attachments::sweep::{self, StoreSweep};
use crate::attachments::testing::{fixture, Fixture};
use crate::error::OkfError;

const WAIT: Duration = Duration::from_secs(5);

/// One sweep pass over the fixture's store.
async fn sweep(fx: &Fixture) -> Result<StoreSweep, OkfError> {
    let db = fx.test.app.main_db().await;
    sweep::sweep_store(&fx.test.app, &db, WAIT).await
}

/// Makes every upload intent and blob row look two days old.
async fn age_everything(fx: &Fixture) {
    for sql in [
        "UPDATE attachment_uploads SET created_at = now() - interval '2 days'",
        "UPDATE attachment_blobs SET created_at = now() - interval '2 days'",
    ] {
        sqlx::query(sql).execute(&fx.pool()).await.unwrap();
    }
}

/// Starts an upload that fails after its intent row and objects exist: an
/// unfinalized intent, as a crash between P4's steps 2 and 3 leaves.
async fn crashed_upload(fx: &Fixture, bytes: &'static [u8]) {
    // Boxed: ingest's future is large, and a test holds several of them on a
    // small thread stack.
    Box::pin(async move {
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
        let path = AttachmentPath::new("a.md", AttachmentName::new("lost.txt").unwrap()).unwrap();
        ingest::stage_with_fault(
            &fx.ctx,
            &pinned,
            &path,
            Source::Bytes(Bytes::from_static(bytes)),
            None,
            None,
            Some(fault),
        )
        .await
        .unwrap_err();
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stale_unfinalized_intent_loses_its_objects_and_row() {
    let fx = fixture(|_| {}).await;
    crashed_upload(&fx, b"never staged").await;
    assert_eq!(fx.count("attachment_uploads").await, 1);
    assert!(fx.objects() > 0);
    age_everything(&fx).await;

    let swept = sweep(&fx).await.unwrap();

    assert_eq!(swept.stale_intents, 1);
    assert_eq!(fx.count("attachment_uploads").await, 0);
    assert_eq!(fx.objects(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_young_intent_is_left_alone() {
    let fx = fixture(|_| {}).await;
    crashed_upload(&fx, b"still uploading").await;
    let objects = fx.objects();

    let swept = sweep(&fx).await.unwrap();

    assert_eq!(swept, StoreSweep::default());
    assert_eq!(fx.count("attachment_uploads").await, 1);
    assert_eq!(fx.objects(), objects);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_finalized_intent_loses_only_its_temporary_copy() {
    let fx = fixture(|_| {}).await;
    stage(&fx, "notes.txt", b"hello attachments\n").await;
    // Step 4 failed after the commit: the row is finalized, `tmp/{id}` remains.
    let intent = uuid::Uuid::new_v4();
    let catalog = fx.catalog_id().await;
    sqlx::query(
        "INSERT INTO attachment_uploads (id, catalog_id, finalized_at, created_at) \
         VALUES ($1, $2, now(), now())",
    )
    .bind(intent)
    .bind(catalog)
    .execute(&fx.pool())
    .await
    .unwrap();
    let blobs = fx.count("attachment_blobs").await;

    let swept = sweep(&fx).await.unwrap();

    assert_eq!(swept.finalized_intents, 1);
    assert_eq!(fx.count("attachment_uploads").await, 0);
    assert_eq!(fx.count("attachment_blobs").await, blobs);
    assert_eq!(fx.objects(), 1, "the content object stays");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unpublished_blob_named_by_an_open_manifest_is_kept() {
    let fx = fixture(|_| {}).await;
    stage(&fx, "notes.txt", b"hello attachments\n").await;
    age_everything(&fx).await;

    let swept = sweep(&fx).await.unwrap();

    assert_eq!(swept, StoreSweep::default());
    assert_eq!(fx.count("attachment_blobs").await, 1);
    assert_eq!(fx.objects(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unpublished_unreferenced_blob_is_removed_with_its_object() {
    let fx = fixture(|_| {}).await;
    stage(&fx, "notes.txt", b"hello attachments\n").await;
    // The changeset's entry goes (a discard); the blob is now unreferenced.
    sqlx::query("DELETE FROM changeset_entries")
        .execute(&fx.pool())
        .await
        .unwrap();
    age_everything(&fx).await;

    let swept = sweep(&fx).await.unwrap();

    assert_eq!(swept.blobs, 1);
    assert_eq!(fx.count("attachment_blobs").await, 0);
    assert_eq!(fx.count("attachment_text").await, 0);
    assert_eq!(fx.objects(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_young_unpublished_blob_is_kept() {
    let fx = fixture(|_| {}).await;
    stage(&fx, "notes.txt", b"hello attachments\n").await;
    sqlx::query("DELETE FROM changeset_entries")
        .execute(&fx.pool())
        .await
        .unwrap();

    let swept = sweep(&fx).await.unwrap();

    assert_eq!(swept, StoreSweep::default());
    assert_eq!(fx.count("attachment_blobs").await, 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_published_blob_is_never_swept() {
    let fx = fixture(|_| {}).await;
    stage(&fx, "notes.txt", b"hello attachments\n").await;
    publish_it(&fx).await.unwrap();
    age_everything(&fx).await;

    let swept = sweep(&fx).await.unwrap();

    // No open changeset names it any more, but a published revision does.
    assert_eq!(swept, StoreSweep::default());
    assert_eq!(fx.count("attachment_blobs").await, 1);
    assert_eq!(fx.objects(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_second_pass_finds_nothing() {
    let fx = fixture(|_| {}).await;
    crashed_upload(&fx, b"never staged").await;
    age_everything(&fx).await;

    let first = sweep(&fx).await.unwrap();
    let second = sweep(&fx).await.unwrap();

    assert_eq!(first.stale_intents, 1);
    assert_eq!(second, StoreSweep::default());
}

#[tokio::test(flavor = "multi_thread")]
async fn old_tmp_objects_are_swept_by_age_in_every_bucket() {
    let fx = fixture(|_| {}).await;
    let tmp = fx.dir.path().join("bucket").join("tmp");
    std::fs::create_dir_all(&tmp).unwrap();
    let old = tmp.join(uuid::Uuid::new_v4().to_string());
    let young = tmp.join(uuid::Uuid::new_v4().to_string());
    std::fs::write(&old, b"crashed stream").unwrap();
    std::fs::write(&young, b"live stream").unwrap();
    let two_days_ago = std::time::SystemTime::now() - Duration::from_secs(2 * 24 * 3600);
    std::fs::File::options()
        .write(true)
        .open(&old)
        .unwrap()
        .set_modified(two_days_ago)
        .unwrap();

    let (versions, _) = sweep::sweep_buckets(&fx.test.app).await.unwrap();

    assert_eq!(versions, 1);
    assert!(!old.exists());
    assert!(young.exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn removing_a_catalogs_objects_empties_its_inventory() {
    let fx = fixture(|_| {}).await;
    stage(&fx, "notes.txt", b"hello attachments\n").await;
    crashed_upload(&fx, b"never staged").await;
    let catalog = fx.catalog_id().await;
    let db = fx.test.app.main_db().await;
    let row = crate::store::catalogs::row_by_id(fx.test.app.accounts().executor(), catalog)
        .await
        .unwrap()
        .unwrap();
    let bucket = ingest::BucketHandle::open(&fx.test.app, &row)
        .await
        .unwrap();

    sweep::remove_catalog_objects(&db, &bucket, catalog, WAIT)
        .await
        .unwrap();

    assert_eq!(fx.count("attachment_blobs").await, 0);
    assert_eq!(fx.count("attachment_uploads").await, 0);
    assert_eq!(fx.objects(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn deleting_a_catalog_removes_its_objects_before_its_rows() {
    let fx = fixture(|_| {}).await;
    stage(&fx, "notes.txt", b"hello attachments\n").await;
    publish_it(&fx).await.unwrap();
    assert_eq!(fx.objects(), 1);
    crate::store::catalogs::delete_in(
        fx.test.app.stores(),
        "pg",
        true,
        &crate::store::audit::AuditActor::cli(),
        Utc::now(),
    )
    .await
    .unwrap();

    let report = crate::store::cleanups::run_with_buckets(
        fx.test.app.stores(),
        Some(fx.test.app.buckets()),
        Utc::now(),
    )
    .await
    .unwrap();

    assert_eq!(fx.objects(), 0, "the content object is gone: {report:?}");
    let left: i64 = sqlx::query_scalar("SELECT count(*) FROM catalogs WHERE name = 'pg'")
        .fetch_one(fx.test.app.accounts().executor())
        .await
        .unwrap();
    assert_eq!(left, 0, "the registry row follows");
}

#[tokio::test(flavor = "multi_thread")]
async fn cleanup_without_a_bucket_registry_keeps_a_catalog_that_has_attachments() {
    let fx = fixture(|_| {}).await;
    stage(&fx, "notes.txt", b"hello attachments\n").await;
    publish_it(&fx).await.unwrap();
    crate::store::catalogs::delete_in(
        fx.test.app.stores(),
        "pg",
        true,
        &crate::store::audit::AuditActor::cli(),
        Utc::now(),
    )
    .await
    .unwrap();

    crate::store::cleanups::run(fx.test.app.stores(), Utc::now())
        .await
        .unwrap();

    // The objects cannot be reached, so nothing is dropped and the next run retries.
    assert_eq!(fx.objects(), 1);
    assert_eq!(fx.count("attachment_blobs").await, 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_younger_intent_protects_its_digest() {
    let fx = fixture(|_| {}).await;
    crashed_upload(&fx, b"shared bytes").await;
    // A second upload of the same bytes is younger; only the first is stale.
    crashed_upload(&fx, b"shared bytes").await;
    sqlx::query(
        "UPDATE attachment_uploads SET created_at = now() - interval '2 days' \
         WHERE id = (SELECT id FROM attachment_uploads ORDER BY created_at LIMIT 1)",
    )
    .execute(&fx.pool())
    .await
    .unwrap();

    let swept = sweep(&fx).await.unwrap();

    assert_eq!(swept.stale_intents, 1);
    assert_eq!(fx.count("attachment_uploads").await, 1);
    // The content object stays for the younger intent.
    assert!(fx.objects() >= 1);
    let young: Vec<u8> = sqlx::query_scalar("SELECT sha256 FROM attachment_uploads")
        .fetch_one(&fx.pool())
        .await
        .unwrap();
    let content_objects = walk_files(&fx.dir.path().join("bucket").join("catalogs"));
    assert_eq!(content_objects.len(), 1, "{young:?}");
}

/// Every regular file under `dir`.
fn walk_files(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut found = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return found;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            found.extend(walk_files(&path));
        } else {
            found.push(path);
        }
    }
    found
}

#[tokio::test(flavor = "multi_thread")]
async fn the_sweep_ignores_legacy_non_json_files_entries() {
    let fx = fixture(|_| {}).await;
    stage(&fx, "notes.txt", b"hello attachments\n").await;
    let catalog = fx.catalog_id().await;
    // An open entry under a `.files/` folder that is plain text, never flagged
    // as a manifest, as a catalog's legacy content leaves; and one that is
    // flagged but whose catalog is not ready. Neither may reach the cast.
    let changeset: i64 = sqlx::query_scalar("SELECT id FROM changesets WHERE handle = $1")
        .bind(&fx.handle)
        .fetch_one(&fx.pool())
        .await
        .unwrap();
    for (path, flagged) in [
        ("example.files/notes.txt", false),
        ("other.files/x.txt", true),
    ] {
        sqlx::query(
            "INSERT INTO changeset_entries (changeset_id, path, content, executable, attachment_manifest) \
             VALUES ($1, $2, $3, false, $4)",
        )
        .bind(changeset)
        .bind(path)
        .bind(b"plain text, not json".as_slice())
        .bind(flagged)
        .execute(&fx.pool())
        .await
        .unwrap();
    }
    sqlx::query("UPDATE catalog_state SET attachments_ready_at = NULL WHERE id = $1")
        .bind(catalog)
        .execute(&fx.pool())
        .await
        .unwrap();
    sqlx::query("DELETE FROM changeset_entries WHERE path = 'a.files/notes.txt'")
        .execute(&fx.pool())
        .await
        .unwrap();
    age_everything(&fx).await;

    let swept = sweep(&fx).await.expect("no cast error");

    assert_eq!(swept.blobs, 1, "the eligible blob is still removed");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_upload_racing_a_sweep_of_the_same_digest_keeps_its_bytes() {
    let fx = fixture(|_| {}).await;
    let bytes: &'static [u8] = b"raced bytes";
    stage(&fx, "first.txt", bytes).await;
    let catalog = fx.catalog_id().await;
    let digest = crate::attachments::manifest::Digest::from_bytes(sha2_of(bytes));
    // The sweep: holds the digest lock, then deletes the object and the row.
    let db = fx.test.app.main_db().await;
    let mut tx = crate::stores::bounded::store_tx(&db, WAIT).await.unwrap();
    crate::attachments::lock_digest(&mut tx, catalog, &digest)
        .await
        .unwrap();
    // The upload of the same bytes starts and waits on the lock in finalize;
    // meanwhile the "sweep" deletes the object and the row, and commits.
    let upload = async {
        let pinned = fx
            .ctx
            .changeset(&fx.handle, crate::store::keys::Access::Write)
            .await
            .unwrap();
        let path = AttachmentPath::new("a.md", AttachmentName::new("second.txt").unwrap()).unwrap();
        Box::pin(ingest::stage(
            &fx.ctx,
            &pinned,
            &path,
            Source::Bytes(Bytes::from_static(b"raced bytes")),
            None,
            None,
        ))
        .await
    };
    let sweeping = async {
        wait_for_lock_waiter(&fx).await;
        for file in walk_files(&fx.dir.path().join("bucket").join("catalogs")) {
            std::fs::remove_file(file).unwrap();
        }
        sqlx::query("DELETE FROM attachment_blobs WHERE catalog_id = $1")
            .bind(catalog)
            .execute(&mut tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
    };
    let (uploaded, ()) = tokio::join!(upload, sweeping);
    uploaded.unwrap();

    let content = walk_files(&fx.dir.path().join("bucket").join("catalogs"));
    assert_eq!(content.len(), 1, "the upload re-copied the content object");
    assert_eq!(std::fs::read(&content[0]).unwrap(), bytes);
}

/// The SHA-256 of `bytes`.
fn sha2_of(bytes: &[u8]) -> [u8; 32] {
    use sha2::{Digest as _, Sha256};
    Sha256::digest(bytes).into()
}

/// Waits until a database session is blocked on an advisory lock.
async fn wait_for_lock_waiter(fx: &Fixture) {
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    loop {
        let waiting: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_locks WHERE locktype = 'advisory' AND NOT granted",
        )
        .fetch_one(&fx.pool())
        .await
        .unwrap();
        if waiting > 0 {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the upload never waited for the digest lock"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn deleting_a_catalog_right_after_a_crash_after_promote_removes_the_promoted_object() {
    let fx = fixture(|_| {}).await;
    crashed_upload(&fx, b"promoted then crashed").await;
    assert_eq!(fx.objects(), 2, "the tmp copy and the promoted object");
    crate::store::catalogs::delete_in(
        fx.test.app.stores(),
        "pg",
        true,
        &crate::store::audit::AuditActor::cli(),
        Utc::now(),
    )
    .await
    .unwrap();

    crate::store::cleanups::run_with_buckets(
        fx.test.app.stores(),
        Some(fx.test.app.buckets()),
        Utc::now(),
    )
    .await
    .unwrap();

    assert_eq!(fx.objects(), 0);
    assert_eq!(fx.count("attachment_uploads").await, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn finalize_refuses_when_catalog_cleanup_removed_its_intent() {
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
    let bucket = ingest::BucketHandle::open(app, &catalog).await.unwrap();
    crate::store::catalogs::delete_in(
        app.stores(),
        "pg",
        true,
        &crate::store::audit::AuditActor::cli(),
        Utc::now(),
    )
    .await
    .unwrap();
    crate::store::cleanups::run_with_buckets(app.stores(), Some(app.buckets()), Utc::now())
        .await
        .unwrap();
    let mut tx = fx.pool().begin().await.unwrap();
    let finalizing = ingest::Finalizing {
        catalog_id: catalog.id,
        bucket: &bucket,
        now: Utc::now(),
        published_at: None,
    };

    let error = ingest::finalize(&mut *tx, &finalizing, &[prepared])
        .await
        .unwrap_err();
    drop(tx);

    assert_eq!(error.kind(), "Refused");
    assert_eq!(fx.objects(), 0, "no content object exists for the digest");
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn catalog_cleanup_survives_a_bucket_outage_and_resumes() {
    use std::os::unix::fs::PermissionsExt;

    let fx = fixture(|_| {}).await;
    stage(&fx, "notes.txt", b"hello attachments\n").await;
    publish_it(&fx).await.unwrap();
    let object = walk_files(&fx.dir.path().join("bucket").join("catalogs")).remove(0);
    let folder = object.parent().unwrap().to_path_buf();
    crate::store::catalogs::delete_in(
        fx.test.app.stores(),
        "pg",
        true,
        &crate::store::audit::AuditActor::cli(),
        Utc::now(),
    )
    .await
    .unwrap();
    // The outage: the object's directory refuses deletes.
    std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o555)).unwrap();
    let during = crate::store::cleanups::run_with_buckets(
        fx.test.app.stores(),
        Some(fx.test.app.buckets()),
        Utc::now(),
    )
    .await
    .unwrap();
    std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o755)).unwrap();

    assert_eq!(during.failed, 1, "the cleanup is retried");
    assert_eq!(
        fx.count("attachment_blobs").await,
        1,
        "the inventory is kept"
    );
    assert_eq!(fx.objects(), 1);

    let after = crate::store::cleanups::run_with_buckets(
        fx.test.app.stores(),
        Some(fx.test.app.buckets()),
        Utc::now(),
    )
    .await
    .unwrap();

    assert_eq!(after.failed, 0);
    assert_eq!(fx.objects(), 0);
    assert_eq!(fx.count("attachment_blobs").await, 0);
}
