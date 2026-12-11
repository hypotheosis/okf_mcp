//! The re-upload hold after a purge (issue #1504): a digest purged from a
//! catalog is refused there until `PURGE_REUPLOAD_HOLD` has passed, and its
//! row is removed once it has.

use std::time::Duration;

use chrono::{DateTime, TimeZone, Utc};

use crate::attachments::manifest::Digest;
use crate::attachments::purge_hold::{
    check, prune, record, PURGE_REUPLOAD_HOLD, PURGE_REUPLOAD_SKEW,
};
use crate::attachments::sweep;
use crate::attachments::testing::{fixture, fixture_with_clock, Fixture, MovableClock};
use crate::attachments::token::DOWNLOAD_LIFETIME;
use crate::error::OkfError;
use crate::mcp::attachments::{
    attach_inline, purge_attachment, AttachInlineParams, PurgeAttachmentParams,
};
use crate::mcp::changesets::{publish, PublishParams};
use crate::mcp::testing::open;

const PIC: &str = "diagram text\n";
const OTHER: &str = "another picture\n";

fn at(seconds: i64) -> DateTime<Utc> {
    Utc.timestamp_opt(1_800_000_000 + seconds, 0).unwrap()
}

fn digest(byte: u8) -> Digest {
    Digest::from_bytes([byte; 32])
}

fn secs(duration: Duration) -> i64 {
    i64::try_from(duration.as_secs()).unwrap()
}

/// The digest of `text`.
fn digest_of(text: &str) -> Digest {
    use sha2::{Digest as _, Sha256};
    Digest::from_bytes(Sha256::digest(text.as_bytes()).into())
}

/// Stages `text` as `name` in a changeset of its own.
async fn attach_to(fx: &Fixture, handle: &str, name: &str, text: &str) -> Result<(), OkfError> {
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
    .map(|_| ())
}

/// Stages `text` as `name` in a fresh changeset.
async fn attach(fx: &Fixture, name: &str, text: &str) -> Result<(), OkfError> {
    let handle = open(&fx.ctx).await;
    attach_to(fx, &handle, name, text).await
}

/// Attaches and publishes `text` as `name`, then purges it.
async fn attach_and_purge(fx: &Fixture, name: &str, text: &str) {
    let handle = open(&fx.ctx).await;
    attach_to(fx, &handle, name, text).await.expect("stage");
    publish(
        &fx.ctx,
        PublishParams {
            message: "attach".to_string(),
            changeset: handle,
            override_lint: false,
        },
    )
    .await
    .expect("publish");
    Box::pin(purge_attachment(
        &fx.ctx,
        PurgeAttachmentParams {
            path: format!("a.files/{name}"),
            sha256: digest_of(text).to_string(),
            catalog: None,
        },
    ))
    .await
    .expect("purge");
}

/// Moves every purge row's time back by `by`.
async fn age_holds(fx: &Fixture, by: Duration) {
    sqlx::query(
        "UPDATE attachment_purged_digests SET purged_at = purged_at - $1 * interval '1 second'",
    )
    .bind(secs(by) as f64)
    .execute(&fx.pool())
    .await
    .unwrap();
}

#[test]
fn the_hold_is_the_download_lifetime_plus_the_skew() {
    assert_eq!(PURGE_REUPLOAD_HOLD, DOWNLOAD_LIFETIME + PURGE_REUPLOAD_SKEW);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_purged_digest_is_refused_until_the_hold_has_passed() {
    let fx = fixture(|_| {}).await;
    let catalog = fx.catalog_id().await;
    let pool = fx.pool();
    let mut conn = pool.acquire().await.unwrap();
    record(&mut *conn, catalog, &digest(1), at(0))
        .await
        .unwrap();
    let hold = secs(PURGE_REUPLOAD_HOLD);

    let just_before = check(&mut *conn, catalog, &digest(1), at(hold - 1)).await;
    let at_expiry = check(&mut *conn, catalog, &digest(1), at(hold)).await;
    let other_digest = check(&mut *conn, catalog, &digest(2), at(1)).await;
    let other_catalog = check(&mut *conn, catalog + 1, &digest(1), at(1)).await;

    let Err(OkfError::Refused { reason }) = just_before else {
        panic!("{just_before:?}");
    };
    assert_eq!(
        reason,
        format!(
            "this content was purged recently; try again after {}",
            at(hold).to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
        )
    );
    assert!(at_expiry.is_ok());
    assert!(other_digest.is_ok());
    assert!(other_catalog.is_ok());
}

#[tokio::test(flavor = "multi_thread")]
async fn attaching_purged_bytes_again_is_refused_then_allowed_after_the_hold() {
    let fx = fixture(|_| {}).await;
    attach_and_purge(&fx, "pic.txt", PIC).await;
    let uploads_before = fx.count("attachment_uploads").await;

    let again = attach(&fx, "again.txt", PIC).await;
    let different = attach(&fx, "other.txt", OTHER).await;

    let Err(OkfError::Refused { reason }) = again else {
        panic!("{again:?}");
    };
    assert!(
        reason.starts_with("this content was purged recently; try again after "),
        "{reason}"
    );
    assert!(different.is_ok(), "{different:?}");
    // The refused upload left no intent behind.
    assert_eq!(fx.count("attachment_uploads").await, uploads_before);

    age_holds(&fx, PURGE_REUPLOAD_HOLD + Duration::from_secs(1)).await;
    attach(&fx, "again.txt", PIC)
        .await
        .expect("after the hold the bytes are accepted");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_prune_removes_expired_rows_and_keeps_live_ones() {
    let fx = fixture(|_| {}).await;
    let catalog = fx.catalog_id().await;
    let pool = fx.pool();
    let mut conn = pool.acquire().await.unwrap();
    let now = at(10_000);
    let hold = secs(PURGE_REUPLOAD_HOLD);
    sqlx::query(
        "INSERT INTO attachment_purged_digests (catalog_id, sha256, purged_at) VALUES \
         ($1, $2, $5), ($1, $3, $6), ($1, $4, $7)",
    )
    .bind(catalog)
    .bind(digest(1).as_bytes().as_slice())
    .bind(digest(2).as_bytes().as_slice())
    .bind(digest(3).as_bytes().as_slice())
    .bind(now - chrono::Duration::seconds(hold + 1))
    .bind(now - chrono::Duration::seconds(hold - 1))
    .bind(now)
    .execute(&mut *conn)
    .await
    .unwrap();

    let removed = prune(&mut *conn, now).await.unwrap();

    assert_eq!(removed, 1);
    let kept: Vec<Vec<u8>> =
        sqlx::query_scalar("SELECT sha256 FROM attachment_purged_digests ORDER BY sha256")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(
        kept,
        [digest(2).as_bytes().to_vec(), digest(3).as_bytes().to_vec()]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_housekeeping_sweep_prunes_expired_rows() {
    let fx = fixture(|_| {}).await;
    attach_and_purge(&fx, "pic.txt", PIC).await;
    let db = fx.test.app.main_db().await;
    let live = sweep::sweep_store(&fx.test.app, &db, Duration::from_secs(5))
        .await
        .unwrap();
    assert_eq!(live.purge_holds, 0);
    assert_eq!(fx.count("attachment_purged_digests").await, 1);

    age_holds(&fx, PURGE_REUPLOAD_HOLD + Duration::from_secs(1)).await;
    let expired = sweep::sweep_store(&fx.test.app, &db, Duration::from_secs(5))
        .await
        .unwrap();

    assert_eq!(expired.purge_holds, 1);
    assert_eq!(fx.count("attachment_purged_digests").await, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_second_purge_of_a_digest_restarts_its_hold() {
    let fx = fixture(|_| {}).await;
    let catalog = fx.catalog_id().await;
    let pool = fx.pool();
    let mut conn = pool.acquire().await.unwrap();
    record(&mut *conn, catalog, &digest(2), at(5))
        .await
        .unwrap();
    record(&mut *conn, catalog, &digest(2), at(50))
        .await
        .unwrap();

    let rows: Vec<(Vec<u8>, DateTime<Utc>)> =
        sqlx::query_as("SELECT sha256, purged_at FROM attachment_purged_digests")
            .fetch_all(&pool)
            .await
            .unwrap();

    assert_eq!(rows, [(digest(2).as_bytes().to_vec(), at(50))]);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_upload_deletes_the_expired_row_of_its_own_digest_only() {
    let fx = fixture(|_| {}).await;
    let catalog = fx.catalog_id().await;
    attach_and_purge(&fx, "pic.txt", PIC).await;
    // Another digest's expired row, which only the housekeeping sweep removes.
    sqlx::query(
        "INSERT INTO attachment_purged_digests (catalog_id, sha256, purged_at) \
         VALUES ($1, $2, now() - interval '1 day')",
    )
    .bind(catalog)
    .bind(digest(9).as_bytes().as_slice())
    .execute(&fx.pool())
    .await
    .unwrap();
    age_holds(&fx, PURGE_REUPLOAD_HOLD + Duration::from_secs(1)).await;
    assert_eq!(fx.count("attachment_purged_digests").await, 2);

    attach(&fx, "again.txt", PIC)
        .await
        .expect("the hold has passed");

    let left: Vec<Vec<u8>> = sqlx::query_scalar("SELECT sha256 FROM attachment_purged_digests")
        .fetch_all(&fx.pool())
        .await
        .unwrap();
    assert_eq!(left, [digest(9).as_bytes().to_vec()]);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_sweep_step_on_a_locked_expired_row_fails_within_the_database_wait() {
    use crate::test_locks::expect_row_lock_waiter;

    let fx = fixture(|_| {}).await;
    let catalog = fx.catalog_id().await;
    sqlx::query(
        "INSERT INTO attachment_purged_digests (catalog_id, sha256, purged_at) \
         VALUES ($1, $2, now() - interval '1 day')",
    )
    .bind(catalog)
    .bind(digest(1).as_bytes().as_slice())
    .execute(&fx.pool())
    .await
    .unwrap();
    let mut blocker = fx.pool().begin().await.unwrap();
    sqlx::query("SELECT 1 FROM attachment_purged_digests FOR UPDATE")
        .execute(&mut *blocker)
        .await
        .unwrap();
    let holder: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *blocker)
        .await
        .unwrap();
    let app = std::sync::Arc::clone(&fx.test.app);
    let sweeping = tokio::spawn(async move {
        let db = app.main_db().await;
        sweep::sweep_store(&app, &db, Duration::from_millis(500)).await
    });

    // The step is waiting on the row, then the database bound fails it.
    expect_row_lock_waiter(&fx.pool(), holder, "attachment_purged_digests").await;
    let swept = tokio::time::timeout(Duration::from_secs(10), sweeping)
        .await
        .expect("the step ends within its bound, not after the blocker")
        .expect("joined");

    assert!(swept.is_err(), "{swept:?}");
    assert_eq!(fx.count("attachment_purged_digests").await, 1);
    blocker.rollback().await.unwrap();
    let again = sweep::sweep_store(
        &fx.test.app,
        &fx.test.app.main_db().await,
        Duration::from_secs(5),
    )
    .await
    .unwrap();
    assert_eq!(again.purge_holds, 1);
}
#[tokio::test(flavor = "multi_thread")]
async fn the_hold_runs_from_the_purge_commit_not_from_its_start() {
    use std::sync::Arc;
    use tokio::sync::Notify;

    use crate::attachments::purge::{commit_purge_with, Pause, PurgeArgs};
    use crate::store::audit::AuditActor;

    let start = at(0);
    let clock = Arc::new(MovableClock::new(start));
    let fx = fixture_with_clock(&[], |_| {}, Arc::clone(&clock) as _).await;
    let handle = open(&fx.ctx).await;
    attach_to(&fx, &handle, "pic.txt", PIC)
        .await
        .expect("stage");
    publish(
        &fx.ctx,
        PublishParams {
            message: "attach".to_string(),
            changeset: handle,
            override_lint: false,
        },
    )
    .await
    .expect("publish");
    let catalog = crate::attachments::ingest::catalog_row(&fx.test.app, fx.catalog_id().await)
        .await
        .expect("the catalog row");
    let pause = Pause {
        reached: Arc::new(Notify::new()),
        resume: Arc::new(Notify::new()),
    };
    let purge = {
        let (app, pause) = (Arc::clone(&fx.test.app), pause.clone());
        tokio::spawn(async move {
            let actor = AuditActor::cli();
            let args = PurgeArgs {
                actor: &actor,
                reason: None,
                owner: None,
                receipt: None,
            };
            commit_purge_with(&app, &catalog, &digest_of(PIC), &args, Some(&pause)).await
        })
    };
    pause.reached.notified().await;
    // The purge started at `start`; a slow lock wait or rewrite passes more
    // than the whole hold before it commits.
    let slow = PURGE_REUPLOAD_HOLD + Duration::from_secs(30);
    clock.advance(slow);
    pause.resume.notify_one();
    purge.await.expect("joined").expect("the purge commits");

    let purged_at: DateTime<Utc> =
        sqlx::query_scalar("SELECT purged_at FROM attachment_purged_digests")
            .fetch_one(&fx.pool())
            .await
            .unwrap();
    assert_eq!(purged_at, start + chrono::Duration::from_std(slow).unwrap());
    // A URL minted just before the commit lives to commit + lifetime, which
    // is inside the hold.
    let catalog_id = fx.catalog_id().await;
    let pool = fx.pool();
    let mut conn = pool.acquire().await.unwrap();
    let url_end = purged_at + chrono::Duration::from_std(DOWNLOAD_LIFETIME).unwrap();
    assert!(check(&mut *conn, catalog_id, &digest_of(PIC), url_end)
        .await
        .is_err());
}

/// A memory bucket whose next presign stops before it signs until told to go
/// on: a download that has passed its blob check and is slow to sign.
#[derive(Debug)]
struct SlowSigner {
    inner: std::sync::Arc<crate::attachments::store::memory::MemoryStore>,
    reached: std::sync::Arc<tokio::sync::Notify>,
    resume: std::sync::Arc<tokio::sync::Notify>,
}

#[async_trait::async_trait]
impl crate::attachments::store::AttachmentStore for SlowSigner {
    async fn put_stream(
        &self,
        key: &crate::attachments::store::ObjectKey,
        body: crate::attachments::store::BodyStream,
        max: u64,
    ) -> Result<(Digest, u64), crate::attachments::store::AttachmentError> {
        self.inner.put_stream(key, body, max).await
    }

    async fn promote(
        &self,
        from: &crate::attachments::store::ObjectKey,
        to: &crate::attachments::store::ObjectKey,
    ) -> Result<(), crate::attachments::store::AttachmentError> {
        self.inner.promote(from, to).await
    }

    async fn head(
        &self,
        key: &crate::attachments::store::ObjectKey,
    ) -> Result<Option<u64>, crate::attachments::store::AttachmentError> {
        self.inner.head(key).await
    }

    async fn get_stream(
        &self,
        key: &crate::attachments::store::ObjectKey,
    ) -> Result<crate::attachments::store::BodyStream, crate::attachments::store::AttachmentError>
    {
        self.inner.get_stream(key).await
    }

    async fn delete_all_versions(
        &self,
        key: &crate::attachments::store::ObjectKey,
    ) -> Result<(), crate::attachments::store::AttachmentError> {
        self.inner.delete_all_versions(key).await
    }

    async fn presign_get(
        &self,
        key: &crate::attachments::store::ObjectKey,
        signed_at: DateTime<Utc>,
        ttl: Duration,
        disposition: &str,
    ) -> Result<Option<url::Url>, crate::attachments::store::AttachmentError> {
        self.reached.notify_one();
        self.resume.notified().await;
        self.inner
            .presign_get(key, signed_at, ttl, disposition)
            .await
    }

    async fn sweep_tmp(
        &self,
        older_than: DateTime<Utc>,
    ) -> Result<crate::attachments::store::TmpSweep, crate::attachments::store::AttachmentError>
    {
        self.inner.sweep_tmp(older_than).await
    }
}

/// A fixture on a movable clock at `at(0)` whose presigning bucket holds
/// `PIC`, published as `a.files/pic.txt`, and signs slowly.
async fn slow_signing_fixture() -> (
    Fixture,
    std::sync::Arc<MovableClock>,
    std::sync::Arc<SlowSigner>,
) {
    use std::sync::Arc;

    let clock = Arc::new(MovableClock::new(at(0)));
    let fx = fixture_with_clock(&[], |_| {}, Arc::clone(&clock) as _).await;
    let signer = Arc::new(SlowSigner {
        inner: fx.presigned_memory_bucket().await,
        reached: Arc::new(tokio::sync::Notify::new()),
        resume: Arc::new(tokio::sync::Notify::new()),
    });
    fx.test
        .app
        .buckets()
        .install_for_test(
            &crate::attachments::buckets::BucketName::default_bucket(),
            Arc::clone(&signer) as _,
        )
        .await;
    let handle = open(&fx.ctx).await;
    attach_to(&fx, &handle, "pic.txt", PIC)
        .await
        .expect("stage");
    publish(
        &fx.ctx,
        PublishParams {
            message: "attach".to_string(),
            changeset: handle,
            override_lint: false,
        },
    )
    .await
    .expect("publish");
    (fx, clock, signer)
}

/// `get_attachment` of the published `PIC`.
async fn download(fx: &Fixture) -> Result<crate::mcp::attachments::AttachmentDownload, OkfError> {
    crate::mcp::attachments::get_attachment(
        &fx.ctx,
        crate::mcp::attachments::GetAttachmentParams {
            path: "a.files/pic.txt".to_string(),
            catalog: None,
            revision: None,
            changeset: None,
            inline: false,
        },
    )
    .await
}

/// The review of PR #1552 (round 3): a download passes its blob check, the
/// purge commits, and the download signs only after more than the skew
/// margin. Its URL must still expire inside the hold.
#[tokio::test(flavor = "multi_thread")]
async fn a_url_signed_after_the_purge_commits_expires_inside_the_hold() {
    use crate::attachments::purge::{commit_purge_with, PurgeArgs};
    use crate::store::audit::AuditActor;

    let (fx, clock, signer) = slow_signing_fixture().await;
    let catalog = crate::attachments::ingest::catalog_row(&fx.test.app, fx.catalog_id().await)
        .await
        .expect("the catalog row");
    let late = PURGE_REUPLOAD_SKEW + Duration::from_secs(30);

    // `join!` polls both futures on this task: the download runs until the
    // signer stops it, then the purge commits and the clock moves on.
    let (link, ()) = tokio::join!(download(&fx), async {
        tokio::time::timeout(Duration::from_secs(30), signer.reached.notified())
            .await
            .expect("the download reaches the signer");
        let actor = AuditActor::cli();
        let args = PurgeArgs {
            actor: &actor,
            reason: None,
            owner: None,
            receipt: None,
        };
        Box::pin(commit_purge_with(
            &fx.test.app,
            &catalog,
            &digest_of(PIC),
            &args,
            None,
        ))
        .await
        .expect("the purge commits");
        clock.advance(late);
        signer.resume.notify_one();
    });

    let link = link.expect("a link, signed after the purge");
    let purged_at: DateTime<Utc> =
        sqlx::query_scalar("SELECT purged_at FROM attachment_purged_digests")
            .fetch_one(&fx.pool())
            .await
            .unwrap();
    assert_eq!(purged_at, at(0));
    // Signed as of the blob read, not of the late signing.
    let expires_at = at(secs(DOWNLOAD_LIFETIME));
    assert_eq!(
        link.expires_at.as_deref(),
        Some(
            expires_at
                .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
                .as_str()
        )
    );
    let url = link.download_url.expect("a presigned url");
    assert!(
        url.contains(&format!("expires={}&", expires_at.timestamp())),
        "{url}"
    );
    // The bytes are still refused at the moment the URL stops working.
    let pool = fx.pool();
    let mut conn = pool.acquire().await.unwrap();
    assert!(
        check(&mut *conn, catalog.id, &digest_of(PIC), expires_at)
            .await
            .is_err(),
        "the hold has ended before the URL"
    );
}

/// A download that takes longer than the link's whole lifetime to sign gets
/// no link rather than a dead one.
#[tokio::test(flavor = "multi_thread")]
async fn a_link_that_expired_while_it_was_signed_is_refused() {
    let (fx, clock, signer) = slow_signing_fixture().await;

    let (link, ()) = tokio::join!(download(&fx), async {
        tokio::time::timeout(Duration::from_secs(30), signer.reached.notified())
            .await
            .expect("the download reaches the signer");
        clock.advance(DOWNLOAD_LIFETIME);
        signer.resume.notify_one();
    });

    let Err(OkfError::Refused { reason }) = link else {
        panic!("{link:?}");
    };
    assert_eq!(
        reason,
        "the download link expired before it could be issued; try again"
    );
}
