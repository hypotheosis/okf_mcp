//! The `prune_attachments` task (attachments plan Task 9, issue #1377): its
//! place in the schedule, and that it does nothing while attachments are off.

use super::{prune_attachment_buckets, prune_store_attachments, Task};
use crate::attachments::testing::fixture;
use crate::stores::bounded::LIMITS;

#[test]
fn the_task_runs_per_store_and_in_the_cluster_job_hourly() {
    assert_eq!(Task::PruneAttachments.as_str(), "prune_attachments");
    assert!(Task::PruneAttachments.runs_per_store());
    assert!(Task::PruneAttachments.runs_on_cluster());
    assert_eq!(
        Task::PruneAttachments.cadence(),
        std::time::Duration::from_secs(3600)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_store_job_removes_stale_leftovers_when_attachments_are_enabled() {
    let fx = fixture(|_| {}).await;
    sqlx::query(
        "INSERT INTO attachment_uploads (id, catalog_id, finalized_at, created_at) \
         VALUES (gen_random_uuid(), $1, now(), now())",
    )
    .bind(fx.catalog_id().await)
    .execute(&fx.pool())
    .await
    .unwrap();
    let db = fx.test.app.main_db().await;

    prune_store_attachments(&fx.test.app, &db, LIMITS)
        .await
        .unwrap();
    prune_attachment_buckets(&fx.test.app).await.unwrap();

    assert_eq!(fx.count("attachment_uploads").await, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_task_does_nothing_while_attachments_are_disabled() {
    let fx = fixture(|config| config.attachments.enabled = false).await;
    sqlx::query(
        "INSERT INTO attachment_uploads (id, catalog_id, finalized_at, created_at) \
         VALUES (gen_random_uuid(), $1, now(), now())",
    )
    .bind(fx.catalog_id().await)
    .execute(&fx.pool())
    .await
    .unwrap();
    let db = fx.test.app.main_db().await;

    prune_store_attachments(&fx.test.app, &db, LIMITS)
        .await
        .unwrap();
    prune_attachment_buckets(&fx.test.app).await.unwrap();

    assert_eq!(fx.count("attachment_uploads").await, 1);
}
