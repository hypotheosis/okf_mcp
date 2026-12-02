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
    use std::os::unix::fs::PermissionsExt;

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
    let tmp_dir = fx.dir.path().join("bucket").join("tmp");
    std::fs::create_dir_all(&tmp_dir).unwrap();
    let tmp_copy = tmp_dir.join(intent.to_string());
    std::fs::write(&tmp_copy, b"hello attachments\n").unwrap();
    let content = walk_files(&fx.dir.path().join("bucket").join("catalogs")).remove(0);
    let blobs = fx.count("attachment_blobs").await;

    // The first pass fails to delete the temporary copy (its directory
    // refuses deletes): the intent is kept for the next pass.
    std::fs::set_permissions(&tmp_dir, std::fs::Permissions::from_mode(0o555)).unwrap();
    let failed = sweep(&fx).await;
    std::fs::set_permissions(&tmp_dir, std::fs::Permissions::from_mode(0o755)).unwrap();

    assert!(failed.is_err(), "the failed delete is reported");
    assert_eq!(fx.count("attachment_uploads").await, 1, "the intent stays");
    assert!(tmp_copy.exists());
    assert!(content.exists(), "the content object is untouched");

    // The retry removes the copy and the row, and still not the content.
    let swept = sweep(&fx).await.unwrap();

    assert_eq!(swept.finalized_intents, 1);
    assert_eq!(fx.count("attachment_uploads").await, 0);
    assert!(!tmp_copy.exists(), "the temporary copy is removed");
    assert!(content.exists(), "the content object stays");
    assert_eq!(fx.count("attachment_blobs").await, blobs);
}

/// A row a concurrent cleanup holds `FOR UPDATE` must not hang the sweep's
/// delete: the database-side bounds fail it within `wait`, the connection
/// goes back to the pool, and a later pass removes the row.
#[tokio::test(flavor = "multi_thread")]
async fn a_sweep_delete_on_a_locked_intent_row_fails_within_its_bound_and_frees_the_connection() {
    let fx = fixture(|_| {}).await;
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
    let mut blocker = fx.pool().begin().await.unwrap();
    sqlx::query("SELECT id FROM attachment_uploads WHERE id = $1 FOR UPDATE")
        .bind(intent)
        .execute(&mut *blocker)
        .await
        .unwrap();
    let db = fx.test.app.main_db().await;
    let started = std::time::Instant::now();

    let blocked = sweep::sweep_store(&fx.test.app, &db, Duration::from_millis(300)).await;

    assert!(blocked.is_err(), "the delete fails on the lock timeout");
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "within the bound, not after the blocker: {:?}",
        started.elapsed()
    );
    assert_eq!(fx.count("attachment_uploads").await, 1);
    // The sweep's connection is back and idle, not waiting on the lock.
    let waiting: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM pg_stat_activity \
         WHERE wait_event_type = 'Lock' AND query LIKE 'DELETE FROM attachment_uploads%'",
    )
    .fetch_one(&fx.pool())
    .await
    .unwrap();
    assert_eq!(waiting, 0, "no sweep statement is still waiting");

    blocker.rollback().await.unwrap();
    let swept = sweep(&fx).await.unwrap();

    assert_eq!(swept.finalized_intents, 1);
    assert_eq!(fx.count("attachment_uploads").await, 0);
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

/// The per-candidate re-check reads only its own catalog's open manifests, and
/// still sees a manifest that names the digest, whoever else has drafts.
#[tokio::test(flavor = "multi_thread")]
async fn the_recheck_keeps_a_blob_an_open_manifest_names_and_removes_one_none_does() {
    let fx = fixture(|_| {}).await;
    stage(&fx, "notes.txt", b"hello attachments\n").await;
    age_everything(&fx).await;
    let catalog = fx.catalog_id().await;
    let sha: Vec<u8> = sqlx::query_scalar("SELECT sha256 FROM attachment_blobs")
        .fetch_one(&fx.pool())
        .await
        .unwrap();
    let digest =
        crate::attachments::manifest::Digest::from_bytes(<[u8; 32]>::try_from(sha).unwrap());
    let db = fx.test.app.main_db().await;
    let row = crate::store::catalogs::row_by_id(fx.test.app.accounts().executor(), catalog)
        .await
        .unwrap()
        .unwrap();
    let bucket = ingest::BucketHandle::open(&fx.test.app, &row)
        .await
        .unwrap();
    let stale = Utc::now() - chrono::TimeDelta::hours(24);

    let named = sweep::remove_unpublished_blob(&db, &bucket, catalog, &digest, stale, WAIT).await;

    assert!(!named.unwrap(), "an open manifest names it");
    assert_eq!(fx.count("attachment_blobs").await, 1);
    assert_eq!(fx.objects(), 1);

    sqlx::query("DELETE FROM changeset_entries")
        .execute(&fx.pool())
        .await
        .unwrap();
    let unnamed = sweep::remove_unpublished_blob(&db, &bucket, catalog, &digest, stale, WAIT).await;

    assert!(unnamed.unwrap(), "nothing names it any more");
    assert_eq!(fx.count("attachment_blobs").await, 0);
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

/// A finalize that holds the catalog's `catalog_state` row (`FOR KEY SHARE`)
/// while a catalog cleanup has already emptied the inventory it saw: the
/// cleanup waits for the row, the finalize commits a new blob, and the cleanup
/// must notice it, remove its object, and only then drop the catalog.
#[tokio::test(flavor = "multi_thread")]
async fn catalog_cleanup_waits_for_a_finalize_then_removes_what_it_committed() {
    use sha2::Digest as _;

    let fx = fixture(|_| {}).await;
    let app = &fx.test.app;
    stage(&fx, "notes.txt", b"hello attachments\n").await;
    publish_it(&fx).await.unwrap();
    let catalog = fx.catalog_id().await;
    let row = ingest::catalog_row(app, catalog).await.unwrap();
    let bucket = ingest::BucketHandle::open(app, &row).await.unwrap();
    crate::store::catalogs::delete_in(
        app.stores(),
        "pg",
        true,
        &crate::store::audit::AuditActor::cli(),
        Utc::now(),
    )
    .await
    .unwrap();

    // The finalize's lock: held from before the cleanup starts.
    let mut finalize = fx.pool().begin().await.unwrap();
    sqlx::query("SELECT 1 FROM catalog_state WHERE id = $1 FOR KEY SHARE")
        .bind(catalog)
        .execute(&mut *finalize)
        .await
        .unwrap();

    let cleanup = async {
        crate::store::cleanups::run_with_buckets(app.stores(), Some(app.buckets()), Utc::now())
            .await
            .unwrap()
    };
    let finalizer = async {
        // Wait until the cleanup is blocked on this very statement: a backend
        // in a lock wait whose query is the catalog-row lock (not any wait).
        let waiting_sql = "SELECT count(*) FROM pg_stat_activity \
             WHERE wait_event_type = 'Lock' AND pid <> pg_backend_pid() \
               AND query LIKE 'SELECT 1 FROM catalog_state WHERE id = $1 FOR UPDATE%'";
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        loop {
            let waiting: i64 = sqlx::query_scalar(waiting_sql)
                .fetch_one(&fx.pool())
                .await
                .unwrap();
            if waiting > 0 {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the cleanup never reached the catalog-row lock"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        // The finalize's work: a new blob row and its object, then commit.
        let bytes = b"arrived during the cleanup";
        let digest =
            crate::attachments::manifest::Digest::from_bytes(sha2::Sha256::digest(bytes).into());
        let key = crate::attachments::store::ObjectKey::blob(&bucket.prefix, catalog, &digest);
        bucket
            .store
            .put_stream(
                &key,
                crate::attachments::store::body_from_bytes(Bytes::from_static(bytes)),
                u64::MAX,
            )
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO attachment_blobs \
                 (catalog_id, sha256, size, created_at, published_at, incarnation) \
             VALUES ($1, $2, $3, now(), now(), $4)",
        )
        .bind(catalog)
        .bind(digest.as_bytes().as_slice())
        .bind(i64::try_from(bytes.len()).unwrap())
        .bind(uuid::Uuid::new_v4())
        .execute(&mut *finalize)
        .await
        .unwrap();
        finalize.commit().await.unwrap();
    };

    let (outcome, ()) = tokio::join!(cleanup, finalizer);

    assert_eq!(outcome.failed, 0);
    assert_eq!(fx.count("attachment_blobs").await, 0, "no inventory");
    assert_eq!(fx.objects(), 0, "no content object, the late one included");
    let remaining: i64 = sqlx::query_scalar("SELECT count(*) FROM catalog_state")
        .fetch_one(&fx.pool())
        .await
        .unwrap();
    assert_eq!(remaining, 0, "the catalog is gone");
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

/// Creates a catalog `bad` whose bucket is not registered, so every cleanup
/// of its candidates fails while the outage lasts. Returns its registry id.
async fn catalog_on_a_missing_bucket(fx: &Fixture) -> i64 {
    let new = crate::store::catalogs::NewCatalog {
        name: "bad",
        display_name: &crate::labels::DisplayName::default(),
        description: "",
        owner_team: crate::db::TEST_TEAM,
    };
    let made = crate::store::catalogs::create_in(
        fx.test.app.stores(),
        &new,
        &crate::store::audit::AuditActor::cli(),
        Utc::now(),
    )
    .await
    .unwrap();
    sqlx::query("UPDATE catalogs SET bucket = 'gone' WHERE id = $1")
        .bind(made.id)
        .execute(fx.test.app.accounts().executor())
        .await
        .unwrap();
    made.id
}

/// How many rows of `table` belong to `catalog`.
async fn rows_of(fx: &Fixture, table: &'static str, catalog: i64) -> i64 {
    let sql = format!("SELECT count(*) FROM {table} WHERE catalog_id = $1");
    sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(catalog)
        .fetch_one(&fx.pool())
        .await
        .unwrap()
}

/// A bucket outage must not starve the other buckets (issue #1510): a full
/// batch of the oldest candidates of every kind belongs to a catalog whose
/// bucket fails, and a younger candidate of a healthy catalog is still
/// reclaimed in the same pass, every pass, while the outage lasts.
#[tokio::test(flavor = "multi_thread")]
async fn a_failing_bucket_with_a_full_batch_of_older_candidates_does_not_starve_a_healthy_one() {
    let fx = fixture(|_| {}).await;
    let healthy = fx.catalog_id().await;
    let bad = catalog_on_a_missing_bucket(&fx).await;
    let batch = sweep::BATCH;
    let pool = fx.pool();
    // The ids are the test's own integers, so they go into the text.
    let statements = [
        // Finalized intents, the failing catalog's older than the healthy one's.
        format!(
            "INSERT INTO attachment_uploads (id, catalog_id, finalized_at, created_at) \
             SELECT gen_random_uuid(), {bad}, now(), \
                    now() - interval '5 days' - n * interval '1 second' \
             FROM generate_series(1, {batch}) n"
        ),
        format!(
            "INSERT INTO attachment_uploads (id, catalog_id, finalized_at, created_at) \
             VALUES (gen_random_uuid(), {healthy}, now(), now() - interval '2 days')"
        ),
        // Stale unfinalized intents.
        format!(
            "INSERT INTO attachment_uploads (id, catalog_id, created_at) \
             SELECT gen_random_uuid(), {bad}, now() - interval '5 days' - n * interval '1 second' \
             FROM generate_series(1, {batch}) n"
        ),
        format!(
            "INSERT INTO attachment_uploads (id, catalog_id, created_at) \
             VALUES (gen_random_uuid(), {healthy}, now() - interval '2 days')"
        ),
        // Unpublished blobs.
        format!(
            "INSERT INTO attachment_blobs (catalog_id, sha256, size, created_at, incarnation) \
             SELECT {bad}, decode(lpad(to_hex(n), 64, '0'), 'hex'), 1, \
                    now() - interval '5 days' - n * interval '1 second', gen_random_uuid() \
             FROM generate_series(1, {batch}) n"
        ),
        format!(
            "INSERT INTO attachment_blobs (catalog_id, sha256, size, created_at, incarnation) \
             VALUES ({healthy}, decode(repeat('ab', 32), 'hex'), 1, now() - interval '2 days', \
                     gen_random_uuid())"
        ),
    ];
    for sql in statements {
        sqlx::query(sqlx::AssertSqlSafe(sql))
            .execute(&pool)
            .await
            .unwrap();
    }

    // Two passes: the outage persists, and each reclaims the healthy
    // catalog's candidates (the second finds nothing left of them).
    let first = sweep(&fx).await;
    let second = sweep(&fx).await;

    assert!(first.is_err() && second.is_err(), "the outage is reported");
    for table in ["attachment_uploads", "attachment_blobs"] {
        assert_eq!(rows_of(&fx, table, healthy).await, 0, "{table}");
    }
    assert_eq!(rows_of(&fx, "attachment_uploads", bad).await, 2 * batch);
    assert_eq!(rows_of(&fx, "attachment_blobs", bad).await, batch);
}
