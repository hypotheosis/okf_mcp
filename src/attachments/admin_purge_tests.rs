//! Admin purge for legal requests (plan Task 15, issue #1383): the request
//! in the account database, the purge in each catalog's store, the receipt
//! that makes it idempotent, the audit entry and the owners' mail. Every
//! refusal test proves the refusal wrote nothing; the guards were
//! revert-checked (see the PR).

use std::time::Duration;

use crate::attachments::admin_purge::{
    drive, resume_open, resume_open_within, start, Aim, Ask, Outcome, RESUME_BATCH, RESUME_LEASE,
};
use crate::attachments::manifest::{Digest, Manifest};
use crate::attachments::purge::{purge_in_catalog, PurgeArgs};
use crate::attachments::testing::{fixture, Fixture, NOTE};
use crate::error::OkfError;
use crate::mcp::attachments::{attach_inline, AttachInlineParams};
use crate::mcp::changesets::{publish, PublishParams};
use crate::mcp::context::ToolContext;
use crate::mcp::testing::{cached_principal, context, open, staff_root, stored_secret_of};
use crate::store::attachment_purges;
use crate::store::audit::testing::entries;
use crate::store::audit::{AuditActor, Source, Via};
use crate::store::keys::Access;
use crate::stores::StoreName;

/// The bytes every catalog holds.
pub(crate) const PIC: &str = "diagram text\n";
/// Bytes only one catalog holds.
pub(crate) const OTHER: &str = "another picture\n";
/// The attachment's path in every catalog.
pub(crate) const PATH: &str = "a.files/pic.txt";

/// Three catalogs holding the same bytes: `pg` and `pg2` on the `main`
/// store, and `far` on a store of its own; an admin user `staff`, and an
/// owner with an address.
pub(crate) struct World {
    /// The app, `pg`'s context and the bucket.
    pub(crate) fx: Fixture,
    /// `far`'s store.
    pub(crate) far: StoreName,
    /// The staff user's actor, as an admin key's request makes it.
    pub(crate) admin: AuditActor,
    /// The secret of the staff user's every-catalog admin key.
    pub(crate) staff_key: String,
}

/// The audit actor of `user` acting through a key.
pub(crate) fn key_actor(user_id: &str, label: &str) -> AuditActor {
    AuditActor {
        source: Source::Api,
        credential: Some(format!("key-{label}")),
        user_id: Some(user_id.to_string()),
        label: label.to_string(),
        via: Via::Key,
        operator: true,
        provisioner: false,
        ip: None,
    }
}

/// `users.id` of the user named `name`.
pub(crate) async fn user_id_of(fx: &Fixture, name: &str) -> String {
    sqlx::query_scalar("SELECT id FROM users WHERE name = $1")
        .bind(name)
        .fetch_one(fx.test.app.accounts().executor())
        .await
        .expect("the user")
}

/// The SHA-256 of `text`'s bytes.
pub(crate) fn digest_of(text: &str) -> Digest {
    use sha2::{Digest as _, Sha256};
    Digest::from_bytes(Sha256::digest(text.as_bytes()).into())
}

/// A write key of `TEST_USER` reaching `catalog`, as a context.
async fn ctx_for(fx: &Fixture, catalog: &str) -> ToolContext {
    let secret = stored_secret_of(
        &fx.test,
        crate::db::TEST_USER,
        &format!("key-{catalog}"),
        Access::Write,
        &[catalog],
        false,
    )
    .await;
    context(&fx.test, cached_principal(&fx.test, &secret).await, None)
}

/// Stages `text` as `a.files/pic.txt` of `a.md` in `ctx`'s catalog and
/// publishes it.
async fn publish_pic(ctx: &ToolContext, text: &str) {
    let handle = open(ctx).await;
    // Boxed: ingest's future is large, and a test holds several on a small stack.
    Box::pin(attach_inline(
        ctx,
        AttachInlineParams {
            changeset: handle.clone(),
            concept: "a.md".to_string(),
            filename: "pic.txt".to_string(),
            text: Some(text.to_string()),
            base64: None,
            media_type: None,
        },
    ))
    .await
    .expect("stage the attachment");
    publish(
        ctx,
        PublishParams {
            message: "attach".to_string(),
            changeset: handle,
            override_lint: false,
        },
    )
    .await
    .expect("publish");
}

/// Builds the world: `PIC` is published in all three catalogs.
pub(crate) async fn world() -> World {
    let fx = fixture(|_| {}).await;
    let now = chrono::Utc::now();
    crate::store::users::set_email(
        fx.test.app.accounts().executor(),
        crate::db::TEST_USER,
        Some("owner@example.com"),
        &AuditActor::cli(),
        now,
    )
    .await
    .expect("the owner's address");
    fx.test
        .catalog_on_store(&StoreName::main(), "pg2", &[("a.md", NOTE)])
        .await;
    let far = fx
        .test
        .catalog_on_new_store("store-b", "far", &[("a.md", NOTE)])
        .await;
    let staff_key = staff_root(&fx.test).await;
    crate::store::users::set_admin(
        fx.test.app.accounts().executor(),
        "staff",
        crate::store::users::AdminChange {
            on: true,
            allow_last: false,
        },
        &AuditActor::cli(),
        now,
    )
    .await
    .expect("make staff an admin user");
    let staff_id = user_id_of(&fx, "staff").await;
    publish_pic(&fx.ctx, PIC).await;
    publish_pic(&ctx_for(&fx, "pg2").await, PIC).await;
    publish_pic(&ctx_for(&fx, "far").await, PIC).await;
    World {
        fx,
        far,
        admin: key_actor(&staff_id, "staff-root"),
        staff_key,
    }
}

/// A catalog's id and store.
async fn where_is(w: &World, name: &str) -> (i64, StoreName) {
    let row =
        w.fx.test
            .app
            .catalog_row(name)
            .await
            .expect("resolve")
            .expect("the catalog");
    (row.id, row.store.clone())
}

/// The manifest at `PATH` of catalog `name`.
pub(crate) async fn manifest_in(w: &World, name: &str) -> Manifest {
    let (id, store) = where_is(w, name).await;
    let db = w.fx.test.app.store_db(&store).await.expect("the store");
    let bytes: Vec<u8> =
        sqlx::query_scalar("SELECT content FROM documents WHERE catalog_id = $1 AND path = $2")
            .bind(id)
            .bind(PATH)
            .fetch_one(db.executor())
            .await
            .expect("the document");
    Manifest::from_bytes(&bytes).expect("a manifest")
}

/// How many rows `sql` counts in the account database.
pub(crate) async fn account_count(w: &World, sql: &'static str) -> i64 {
    sqlx::query_scalar(sql)
        .fetch_one(w.fx.test.app.accounts().executor())
        .await
        .expect("count")
}

/// Everything an admin purge writes, in the account database and the
/// stores, to compare before and after a refusal.
pub(crate) async fn everything(w: &World) -> Vec<String> {
    let mut out = [
        account_count(w, "SELECT count(*) FROM attachment_admin_purges").await,
        account_count(w, "SELECT count(*) FROM attachment_admin_purge_stores").await,
        account_count(w, "SELECT count(*) FROM attachment_admin_purge_targets").await,
        // The provisioner gate records its own refusals; they are not the purge's.
        account_count(
            w,
            "SELECT count(*) FROM audit_entries WHERE action <> 'provisioner.refused'",
        )
        .await,
        account_count(w, "SELECT count(*) FROM apalis.jobs").await,
    ]
    .iter()
    .map(ToString::to_string)
    .collect::<Vec<_>>();
    for name in ["pg", "pg2", "far"] {
        let (id, store) = where_is(w, name).await;
        let db = w.fx.test.app.store_db(&store).await.expect("the store");
        let rows: (i64, i64, i64, i64) = sqlx::query_as(
            "SELECT (SELECT count(*) FROM attachment_purge_receipts WHERE catalog_id = $1), \
                    (SELECT count(*) FROM attachment_blobs WHERE catalog_id = $1), \
                    (SELECT generation FROM catalog_state WHERE id = $1), \
                    (SELECT count(*) FROM documents WHERE catalog_id = $1 AND kind = 'attachment' \
                       AND content::text LIKE '%purged%')",
        )
        .bind(id)
        .fetch_one(db.executor())
        .await
        .expect("a catalog's rows");
        out.push(format!("{name}:{rows:?}"));
        out.push(is_live(&manifest_in(w, name).await).to_string());
    }
    out.push(w.fx.objects().to_string());
    out
}

/// Whether `manifest` still holds bytes.
pub(crate) fn is_live(manifest: &Manifest) -> bool {
    matches!(manifest, Manifest::Live { .. })
}

/// `ask` for `PIC`'s digest.
fn ask_digest(reason: &str) -> Ask<'_> {
    Ask {
        reason,
        aim: Aim::Digest(digest_of(PIC)),
    }
}

/// Starts a request, bounded in time.
async fn run_start(w: &World, actor: &AuditActor, ask: Ask<'_>) -> Result<Outcome, OkfError> {
    tokio::time::timeout(
        Duration::from_secs(120),
        Box::pin(start(&w.fx.test.app, actor, ask)),
    )
    .await
    .expect("the request finishes in time")
}

#[tokio::test(flavor = "multi_thread")]
async fn a_digest_purge_tombstones_every_catalog_on_every_store_and_finishes() {
    let w = world().await;
    assert!(w.fx.objects() >= 3);

    let outcome = run_start(&w, &w.admin, ask_digest("court order 7"))
        .await
        .expect("the purge");

    assert!(outcome.progress.completed);
    assert_eq!(outcome.catalog_count, 3);
    assert_eq!(
        (
            outcome.progress.targets,
            outcome.progress.purged,
            outcome.progress.notified
        ),
        (3, 3, 3)
    );
    assert!(outcome.progress.pending_stores.is_empty());
    for name in ["pg", "pg2", "far"] {
        assert!(
            matches!(manifest_in(&w, name).await, Manifest::Purged { .. }),
            "{name}"
        );
    }
    assert_eq!(w.fx.objects(), 0);
    // The reports name each catalog and its path.
    let mut names: Vec<&str> = outcome
        .catalogs
        .iter()
        .map(|r| r.catalog.as_str())
        .collect();
    names.sort_unstable();
    assert_eq!(names, ["far", "pg", "pg2"]);
    assert!(outcome
        .catalogs
        .iter()
        .all(|report| report.path_count == 1 && report.paths[0].path == format!("/{PATH}")));
}

#[tokio::test(flavor = "multi_thread")]
async fn each_catalog_gets_an_account_audit_entry_with_the_reason_and_one_mail_to_its_owner() {
    let w = world().await;
    let mail_before = account_count(&w, "SELECT count(*) FROM apalis.jobs").await;

    run_start(&w, &w.admin, ask_digest("court order 7"))
        .await
        .expect("the purge");

    let recorded = entries(
        w.fx.test.app.accounts().executor(),
        "attachment.admin_purged",
    )
    .await;
    let mut targets: Vec<&str> = recorded
        .iter()
        .map(|entry| entry.target.as_deref().expect("a catalog target"))
        .collect();
    targets.sort_unstable();
    assert_eq!(targets, ["far", "pg", "pg2"]);
    for entry in &recorded {
        assert_eq!(entry.target_kind, "catalog");
        assert_eq!(entry.source, "api");
        assert_eq!(entry.actor_person.as_deref(), Some("staff"));
        assert_eq!(entry.details["reason"], "court order 7");
        assert_eq!(entry.details["sha256"], digest_of(PIC).to_string());
        assert_eq!(entry.details["path_count"], 1);
        assert!(entry.details["request"].is_string());
    }
    // One mail per catalog to the owner team's owner; the text names the
    // reason and the path and never the digest's request internals.
    let mails: Vec<(String, String)> = sqlx::query_as(
        "SELECT convert_from(job, 'UTF8')::jsonb -> 'mail' ->> 'subject', \
                convert_from(job, 'UTF8')::jsonb -> 'mail' ->> 'text' \
         FROM apalis.jobs WHERE convert_from(job, 'UTF8')::jsonb -> 'mail' ->> 'subject' \
         LIKE 'An operator removed attachments%'",
    )
    .fetch_all(w.fx.test.app.accounts().executor())
    .await
    .expect("the mail");
    assert_eq!(mails.len(), 3, "{mails:?}");
    assert_eq!(
        account_count(&w, "SELECT count(*) FROM apalis.jobs").await,
        mail_before + 3
    );
    for (_, text) in &mails {
        assert!(text.contains("court order 7"), "{text}");
        assert!(text.contains(PATH), "{text}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_repeated_run_purges_and_notifies_nothing_more() {
    let w = world().await;
    let first = run_start(&w, &w.admin, ask_digest("court order 7"))
        .await
        .expect("the purge");
    let before = everything(&w).await;

    let again = drive(&w.fx.test.app, first.progress.id)
        .await
        .expect("a repeat");

    assert!(again.progress.completed);
    assert_eq!(again.catalog_count, 0);
    assert_eq!(everything(&w).await, before);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_crash_after_the_catalog_committed_is_finished_from_its_receipt_with_one_notice() {
    let w = world().await;
    let app = &w.fx.test.app;
    // The request is recorded, and `pg` is purged under its id, but the
    // process "died" before the target was marked or anyone was told.
    let id = uuid::Uuid::new_v4();
    let (pg_id, pg_store) = where_is(&w, "pg").await;
    attachment_purges::create(
        app.accounts().executor(),
        &attachment_purges::NewRequest {
            id,
            actor: &w.admin,
            reason: "court order 7",
            digest: digest_of(PIC),
            scope: attachment_purges::Scope::Digest {
                stores: app.stores().all().await.expect("stores"),
            },
        },
        chrono::Utc::now(),
    )
    .await
    .expect("record the request");
    // The main store was searched before the crash: its catalogs are targets.
    let main = app.store_db(&StoreName::main()).await.expect("main");
    let held = crate::attachments::purge::catalogs_holding(main.executor(), &digest_of(PIC))
        .await
        .expect("the holders");
    assert_eq!(held.len(), 2);
    attachment_purges::record_discovery(
        app.accounts().executor(),
        id,
        &StoreName::main(),
        &held,
        chrono::Utc::now(),
    )
    .await
    .expect("record the discovery");
    let row = crate::store::catalogs::row_by_id(app.accounts().executor(), pg_id)
        .await
        .expect("row")
        .expect("pg");
    assert_eq!(row.store, pg_store);
    let args = PurgeArgs {
        actor: &w.admin,
        reason: Some("court order 7"),
        owner: None,
        receipt: Some(id),
    };
    Box::pin(purge_in_catalog(app, &row, &digest_of(PIC), &args))
        .await
        .expect("the first purge");
    let first_manifest = format!("{:?}", manifest_in(&w, "pg").await);

    let outcome = drive(app, id).await.expect("resume");

    assert!(outcome.progress.completed);
    // `pg`'s report is the receipt's: the path the first run purged.
    let pg = outcome
        .catalogs
        .iter()
        .find(|report| report.catalog == "pg")
        .expect("pg's report");
    assert_eq!(pg.path_count, 1);
    assert_eq!(format!("{:?}", manifest_in(&w, "pg").await), first_manifest);
    let recorded = entries(app.accounts().executor(), "attachment.admin_purged").await;
    assert_eq!(recorded.len(), 3);
    // `pg` was purged by the owner-less core run and again never: one
    // catalog-side audit entry for it.
    let catalog_side = entries(app.accounts().executor(), "catalog.attachment_purged").await;
    let pg_entries = catalog_side
        .iter()
        .filter(|entry| entry.target.as_deref() == Some("pg"))
        .count();
    assert_eq!(pg_entries, 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_repeat_core_purge_under_one_request_id_returns_the_receipt_and_writes_nothing() {
    let w = world().await;
    let app = &w.fx.test.app;
    let id = uuid::Uuid::new_v4();
    let (pg_id, _) = where_is(&w, "pg").await;
    let row = crate::store::catalogs::row_by_id(app.accounts().executor(), pg_id)
        .await
        .expect("row")
        .expect("pg");
    let args = PurgeArgs {
        actor: &w.admin,
        reason: Some("court order 7"),
        owner: None,
        receipt: Some(id),
    };
    let first = Box::pin(purge_in_catalog(app, &row, &digest_of(PIC), &args))
        .await
        .expect("first");
    // Another upload of the same bytes after the purge: a retry of the same
    // request must not purge it, where a fresh request would.
    w.fx.expire_purge_holds().await;
    publish_pic(&w.fx.ctx, PIC).await;
    let before = everything(&w).await;

    let second = Box::pin(purge_in_catalog(app, &row, &digest_of(PIC), &args))
        .await
        .expect("second");

    assert_eq!(second, first);
    assert_eq!(everything(&w).await, before);
    assert!(is_live(&manifest_in(&w, "pg").await));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unreachable_store_leaves_the_request_open_and_a_resume_finishes_it() {
    let w = world().await;
    let app = &w.fx.test.app;
    let (host, port): (String, i32) =
        sqlx::query_as("SELECT host, port FROM stores WHERE name = $1")
            .bind(w.far.as_str())
            .fetch_one(app.accounts().executor())
            .await
            .expect("the store's address");
    w.fx.test.make_unreachable(&w.far).await;

    let outcome = run_start(&w, &w.admin, ask_digest("court order 7"))
        .await
        .expect("the request is recorded");

    assert!(!outcome.progress.completed);
    assert_eq!(outcome.progress.pending_stores, [w.far.as_str()]);
    assert_eq!(outcome.progress.notified, 2);
    assert!(matches!(
        manifest_in_main(&w, "pg").await,
        Manifest::Purged { .. }
    ));

    // The store comes back; housekeeping's pass (after the grace) finishes it.
    sqlx::query("UPDATE stores SET host = $2, port = $3 WHERE name = $1")
        .bind(w.far.as_str())
        .bind(&host)
        .bind(port)
        .execute(app.accounts().executor())
        .await
        .expect("restore the address");
    app.stores().forget(&w.far).await;
    sqlx::query("UPDATE attachment_admin_purges SET created_at = created_at - interval '1 hour'")
        .execute(app.accounts().executor())
        .await
        .expect("age the request");
    let resumed = resume_open(app).await.expect("resume");
    assert_eq!(resumed, 1);

    let progress = attachment_purges::progress(app.accounts().executor(), outcome.progress.id)
        .await
        .expect("progress")
        .expect("known");
    assert!(progress.completed, "{progress:?}");
    assert_eq!(progress.notified, 3);
    assert!(matches!(
        manifest_in(&w, "far").await,
        Manifest::Purged { .. }
    ));
    assert_eq!(
        entries(app.accounts().executor(), "attachment.admin_purged")
            .await
            .len(),
        3
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_store_that_fails_at_purge_time_is_reported_pending_and_a_resume_finishes_it() {
    let w = world().await;
    let app = &w.fx.test.app;
    let id = uuid::Uuid::new_v4();
    attachment_purges::create(
        app.accounts().executor(),
        &attachment_purges::NewRequest {
            id,
            actor: &w.admin,
            reason: "court order 7",
            digest: digest_of(PIC),
            scope: attachment_purges::Scope::Digest {
                stores: app.stores().all().await.expect("stores"),
            },
        },
        chrono::Utc::now(),
    )
    .await
    .expect("record the request");
    // Every store is searched while reachable: all three catalogs are targets.
    for store in [StoreName::main(), w.far.clone()] {
        let db = app.store_db(&store).await.expect("the store");
        let held = crate::attachments::purge::catalogs_holding(db.executor(), &digest_of(PIC))
            .await
            .expect("the holders");
        attachment_purges::record_discovery(
            app.accounts().executor(),
            id,
            &store,
            &held,
            chrono::Utc::now(),
        )
        .await
        .expect("record the discovery");
    }
    let (host, port): (String, i32) =
        sqlx::query_as("SELECT host, port FROM stores WHERE name = $1")
            .bind(w.far.as_str())
            .fetch_one(app.accounts().executor())
            .await
            .expect("the store's address");
    // The store goes down after discovery, before its catalog is purged.
    w.fx.test.make_unreachable(&w.far).await;

    let outcome = tokio::time::timeout(Duration::from_secs(120), Box::pin(drive(app, id)))
        .await
        .expect("in time")
        .expect("the pass reports, never errors, for a store that is down");

    assert!(!outcome.progress.completed);
    assert!(outcome.progress.pending_stores.is_empty());
    assert_eq!(outcome.progress.notified, 2);
    assert!(matches!(
        manifest_in_main(&w, "pg").await,
        Manifest::Purged { .. }
    ));

    sqlx::query("UPDATE stores SET host = $2, port = $3 WHERE name = $1")
        .bind(w.far.as_str())
        .bind(&host)
        .bind(port)
        .execute(app.accounts().executor())
        .await
        .expect("restore the address");
    app.stores().forget(&w.far).await;
    // Its manifest is still live: nothing was touched while it was down.
    assert!(is_live(&manifest_in(&w, "far").await));
    sqlx::query("UPDATE attachment_admin_purges SET created_at = created_at - interval '1 hour'")
        .execute(app.accounts().executor())
        .await
        .expect("age the request");
    assert_eq!(resume_open(app).await.expect("resume"), 1);

    let progress = attachment_purges::progress(app.accounts().executor(), id)
        .await
        .expect("progress")
        .expect("known");
    assert!(progress.completed, "{progress:?}");
    assert_eq!(progress.notified, 3);
    assert!(matches!(
        manifest_in(&w, "far").await,
        Manifest::Purged { .. }
    ));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_late_discovery_with_another_result_adds_no_targets_to_a_finished_request() {
    let w = world().await;
    let app = &w.fx.test.app;
    let id = uuid::Uuid::new_v4();
    let (pg_id, _) = where_is(&w, "pg").await;
    let (pg2_id, _) = where_is(&w, "pg2").await;
    attachment_purges::create(
        app.accounts().executor(),
        &attachment_purges::NewRequest {
            id,
            actor: &w.admin,
            reason: "court order 7",
            digest: digest_of(PIC),
            scope: attachment_purges::Scope::Digest {
                stores: vec![StoreName::main()],
            },
        },
        chrono::Utc::now(),
    )
    .await
    .expect("record the request");
    // Two runs read the store as pending and searched different snapshots.
    // The first records its result, and the request is driven to completion.
    attachment_purges::record_discovery(
        app.accounts().executor(),
        id,
        &StoreName::main(),
        &[pg_id],
        chrono::Utc::now(),
    )
    .await
    .expect("the first discovery");
    let done = Box::pin(drive(app, id)).await.expect("complete it");
    assert!(done.progress.completed);
    assert_eq!(done.progress.targets, 1);

    // The second run records its different result late.
    attachment_purges::record_discovery(
        app.accounts().executor(),
        id,
        &StoreName::main(),
        &[pg2_id],
        chrono::Utc::now(),
    )
    .await
    .expect("the late discovery");

    // Nothing was added, and a restart changes nothing.
    let again = Box::pin(drive(app, id)).await.expect("restart");
    assert!(again.progress.completed);
    assert_eq!(again.progress.targets, 1);
    assert!(is_live(&manifest_in(&w, "pg2").await));
}

#[tokio::test(flavor = "multi_thread")]
async fn stuck_requests_cannot_starve_a_later_recoverable_one() {
    let w = world().await;
    let app = &w.fx.test.app;
    // One more than a batch of requests wait on a store that never answers (a
    // name no registry row has: searching it fails at once, every pass), then
    // one waits only on a healthy store (as if its first process crashed).
    let missing = StoreName::parse("never-registered").expect("a store name");
    let mut ids = Vec::new();
    for index in 0..=RESUME_BATCH {
        let id = uuid::Uuid::new_v4();
        let stores = if index < RESUME_BATCH {
            vec![missing.clone()]
        } else {
            vec![StoreName::main()]
        };
        attachment_purges::create(
            app.accounts().executor(),
            &attachment_purges::NewRequest {
                id,
                actor: &w.admin,
                reason: "court order 7",
                digest: digest_of(PIC),
                scope: attachment_purges::Scope::Digest { stores },
            },
            chrono::Utc::now(),
        )
        .await
        .expect("record the request");
        ids.push(id);
    }
    let recoverable = *ids.last().expect("the last");
    // Oldest first, in creation order, all past the grace.
    for (index, id) in ids.iter().enumerate() {
        sqlx::query(
            "UPDATE attachment_admin_purges \
             SET created_at = now() - interval '2 hours' + make_interval(secs => $2) WHERE id = $1",
        )
        .bind(id)
        .bind(index as f64)
        .execute(app.accounts().executor())
        .await
        .expect("age the request");
    }
    let completed = || async {
        attachment_purges::progress(app.accounts().executor(), recoverable)
            .await
            .expect("progress")
            .expect("known")
            .completed
    };

    // The first pass takes the batch of stuck requests, oldest first.
    let batch = tokio::time::timeout(Duration::from_secs(300), Box::pin(resume_open(app)))
        .await
        .expect("in time")
        .expect("resume");
    assert_eq!(batch, RESUME_BATCH as usize);
    assert!(!completed().await);

    // The next one reaches the request nobody has attempted.
    tokio::time::timeout(Duration::from_secs(300), Box::pin(resume_open(app)))
        .await
        .expect("in time")
        .expect("resume");
    assert!(completed().await);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_deleted_target_stays_pending_until_its_object_cleanup_has_run() {
    let w = world().await;
    let app = &w.fx.test.app;
    let id = uuid::Uuid::new_v4();
    let (pg_id, _) = where_is(&w, "pg").await;
    attachment_purges::create(
        app.accounts().executor(),
        &attachment_purges::NewRequest {
            id,
            actor: &w.admin,
            reason: "court order 7",
            digest: digest_of(PIC),
            scope: attachment_purges::Scope::Digest {
                stores: vec![StoreName::main()],
            },
        },
        chrono::Utc::now(),
    )
    .await
    .expect("record the request");
    attachment_purges::record_discovery(
        app.accounts().executor(),
        id,
        &StoreName::main(),
        &[pg_id],
        chrono::Utc::now(),
    )
    .await
    .expect("record the discovery");
    // The catalog is deleted before its target is purged: the registry row
    // is marked and the removal of its objects is owed.
    crate::store::catalogs::delete_in(
        app.stores(),
        "pg",
        true,
        &AuditActor::cli(),
        chrono::Utc::now(),
    )
    .await
    .expect("delete the catalog");
    let objects = w.fx.objects();

    let pending = Box::pin(drive(app, id)).await.expect("drive");
    assert!(!pending.progress.completed, "{:?}", pending.progress);
    // The cleanup runs but cannot reach the bucket: still pending.
    crate::store::cleanups::run(app.stores(), chrono::Utc::now())
        .await
        .expect("a cleanup without a bucket");
    let blocked = Box::pin(drive(app, id)).await.expect("drive");
    assert!(!blocked.progress.completed, "{:?}", blocked.progress);
    assert_eq!(w.fx.objects(), objects);

    // The bucket is back: the cleanup removes the bytes, and then it closes.
    crate::store::cleanups::run_with_buckets(app.stores(), Some(app.buckets()), chrono::Utc::now())
        .await
        .expect("the cleanup");
    assert_eq!(w.fx.objects(), objects - 1);
    let done = Box::pin(drive(app, id)).await.expect("drive");
    assert!(done.progress.completed, "{:?}", done.progress);
    // No catalog is left to notify.
    assert!(
        entries(app.accounts().executor(), "attachment.admin_purged")
            .await
            .is_empty()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_resumption_claim_is_a_lease_a_second_claimant_cannot_take() {
    let w = world().await;
    let pool = w.fx.test.app.accounts().executor();
    let id = uuid::Uuid::new_v4();
    attachment_purges::create(
        pool,
        &attachment_purges::NewRequest {
            id,
            actor: &w.admin,
            reason: "court order 7",
            digest: digest_of(PIC),
            scope: attachment_purges::Scope::Digest {
                stores: vec![StoreName::main()],
            },
        },
        chrono::Utc::now(),
    )
    .await
    .expect("record the request");
    let now = chrono::Utc::now() + chrono::TimeDelta::hours(1);
    let before = now;
    let claim = |at: chrono::DateTime<chrono::Utc>| {
        attachment_purges::claim_open(pool, before, at, RESUME_LEASE, RESUME_BATCH)
    };

    assert_eq!(claim(now).await.expect("first"), [id]);
    // A second claimant, right after and just inside the lease, gets nothing.
    assert!(claim(now).await.expect("second").is_empty());
    let inside = now + RESUME_LEASE - chrono::TimeDelta::seconds(1);
    assert!(claim(inside).await.expect("inside").is_empty());
    // Once the lease has run out it is claimable again.
    let after = now + RESUME_LEASE + chrono::TimeDelta::seconds(1);
    assert_eq!(claim(after).await.expect("after"), [id]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stalled_request_runs_out_of_its_budget_and_does_not_hold_up_a_later_one() {
    let w = world().await;
    let app = &w.fx.test.app;
    let pool = app.accounts().executor();
    let mut ids = Vec::new();
    for _ in 0..2 {
        let id = uuid::Uuid::new_v4();
        attachment_purges::create(
            pool,
            &attachment_purges::NewRequest {
                id,
                actor: &w.admin,
                reason: "court order 7",
                digest: digest_of(PIC),
                scope: attachment_purges::Scope::Digest {
                    stores: vec![StoreName::main()],
                },
            },
            chrono::Utc::now(),
        )
        .await
        .expect("record the request");
        ids.push(id);
    }
    // Both are past the grace, the first the older (so it is claimed first).
    for (index, id) in ids.iter().enumerate() {
        sqlx::query(
            "UPDATE attachment_admin_purges \
             SET created_at = now() - interval '2 hours' + make_interval(secs => $2) WHERE id = $1",
        )
        .bind(id)
        .bind(index as f64)
        .execute(pool)
        .await
        .expect("age the request");
    }
    // The first request stalls: its store row is held by another transaction,
    // so recording its discovery waits for as long as that is held.
    let mut held = pool.begin().await.expect("a holding transaction");
    sqlx::query("SELECT 1 FROM attachment_admin_purge_stores WHERE purge_id = $1 FOR UPDATE")
        .bind(ids[0])
        .fetch_one(&mut *held)
        .await
        .expect("hold the row");

    let started = std::time::Instant::now();
    let run = tokio::time::timeout(
        Duration::from_secs(60),
        Box::pin(resume_open_within(app, Duration::from_secs(2))),
    )
    .await
    .expect("the pass ends")
    .expect("resume");

    assert_eq!(run, 2);
    assert!(started.elapsed() < Duration::from_secs(30));
    let progress = |id| async move {
        attachment_purges::progress(app.accounts().executor(), id)
            .await
            .expect("progress")
            .expect("known")
    };
    assert!(!progress(ids[0]).await.completed);
    assert!(progress(ids[1]).await.completed);
    // The stalled request is still leased: nobody else takes it now.
    let again = attachment_purges::claim_open(
        pool,
        chrono::Utc::now(),
        chrono::Utc::now(),
        RESUME_LEASE,
        RESUME_BATCH,
    )
    .await
    .expect("claim");
    assert!(!again.contains(&ids[0]));
    // Once the stall ends, a drive finishes it.
    held.rollback().await.expect("release");
    assert!(
        Box::pin(drive(app, ids[0]))
            .await
            .expect("drive")
            .progress
            .completed
    );
}

/// [`manifest_in`] for a catalog known to be on `main` (no store lookup that
/// could hit the unreachable store).
async fn manifest_in_main(w: &World, name: &str) -> Manifest {
    manifest_in(w, name).await
}

#[tokio::test(flavor = "multi_thread")]
async fn a_path_request_purges_that_catalogs_digest_only() {
    let w = world().await;
    let outcome = run_start(
        &w,
        &w.admin,
        Ask {
            reason: "court order 8",
            aim: Aim::Path {
                catalog: "pg2",
                path: "/a.files/pic.txt",
            },
        },
    )
    .await
    .expect("the purge");

    assert!(outcome.progress.completed);
    assert_eq!(outcome.catalog_count, 1);
    assert!(matches!(
        manifest_in(&w, "pg2").await,
        Manifest::Purged { .. }
    ));
    assert!(is_live(&manifest_in(&w, "pg").await));
    assert!(is_live(&manifest_in(&w, "far").await));
    let recorded = entries(
        w.fx.test.app.accounts().executor(),
        "attachment.admin_purged",
    )
    .await;
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].target.as_deref(), Some("pg2"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_digest_no_catalog_holds_finishes_at_once_having_done_nothing() {
    let w = world().await;
    let before = everything(&w).await;
    let outcome = run_start(
        &w,
        &w.admin,
        Ask {
            reason: "court order 9",
            aim: Aim::Digest(digest_of(OTHER)),
        },
    )
    .await
    .expect("the request");

    assert!(outcome.progress.completed);
    assert_eq!(outcome.progress.targets, 0);
    let mut after = everything(&w).await;
    // Only the request's own rows differ: one request, two stores.
    assert_eq!(after[0], "1");
    after[0] = before[0].clone();
    after[1] = before[1].clone();
    assert_eq!(after, before);
}

#[tokio::test(flavor = "multi_thread")]
async fn every_refusal_writes_nothing() {
    let w = world().await;
    let app = &w.fx.test.app;
    let alice_id = user_id_of(&w.fx, crate::db::TEST_USER).await;
    let mut provisioner = key_actor(&user_id_of(&w.fx, "staff").await, "provisioner");
    provisioner.provisioner = true;
    let mut no_user = key_actor("unused", "no-user");
    no_user.user_id = None;
    let system = AuditActor {
        source: Source::System,
        via: Via::System,
        ..key_actor("unused", "system")
    };

    // Authorization: a user who is not an admin user, a provisioner, a
    // credential with no user, the system, and an admin user who was demoted.
    let mut refused: Vec<(&str, Result<Outcome, OkfError>)> = Vec::new();
    refused.push((
        "not an admin user",
        run_start(&w, &key_actor(&alice_id, "alice-key"), ask_digest("r")).await,
    ));
    refused.push((
        "provisioner",
        run_start(&w, &provisioner, ask_digest("r")).await,
    ));
    refused.push(("no user", run_start(&w, &no_user, ask_digest("r")).await));
    refused.push(("system", run_start(&w, &system, ask_digest("r")).await));
    crate::store::users::set_admin(
        app.accounts().executor(),
        "staff",
        crate::store::users::AdminChange {
            on: false,
            allow_last: true,
        },
        &AuditActor::cli(),
        chrono::Utc::now(),
    )
    .await
    .expect("demote staff");
    refused.push(("demoted", run_start(&w, &w.admin, ask_digest("r")).await));
    for (what, result) in &refused {
        assert!(
            matches!(result, Err(OkfError::Forbidden { .. })),
            "{what}: {result:?}"
        );
    }
    crate::store::users::set_admin(
        app.accounts().executor(),
        "staff",
        crate::store::users::AdminChange {
            on: true,
            allow_last: false,
        },
        &AuditActor::cli(),
        chrono::Utc::now(),
    )
    .await
    .expect("promote staff again");
    // The demotion and promotion wrote their own audit entries; compare
    // after them.
    let before = everything(&w).await;

    // A caller who may not purge learns nothing about which catalogs or
    // paths exist: the authorization answer comes first.
    let not_staff = key_actor(&alice_id, "alice-key");
    let unknown = run_start(
        &w,
        &not_staff,
        Ask {
            reason: "r",
            aim: Aim::Path {
                catalog: "nowhere",
                path: "/a.files/pic.txt",
            },
        },
    )
    .await;
    assert!(
        matches!(unknown, Err(OkfError::Forbidden { .. })),
        "{unknown:?}"
    );
    // The recording itself refuses too, under the user's lock, whoever calls it.
    for actor in [&not_staff, &provisioner, &no_user, &system] {
        let direct = attachment_purges::create(
            app.accounts().executor(),
            &attachment_purges::NewRequest {
                id: uuid::Uuid::new_v4(),
                actor,
                reason: "r",
                digest: digest_of(PIC),
                scope: attachment_purges::Scope::Digest {
                    stores: vec![StoreName::main()],
                },
            },
            chrono::Utc::now(),
        )
        .await;
        assert!(
            matches!(direct, Err(OkfError::Forbidden { .. })),
            "{direct:?}"
        );
    }

    // Reasons: blank, over-long, a control character.
    for reason in ["", "   ", &"x".repeat(501), "line\nbreak"] {
        let result = run_start(&w, &w.admin, ask_digest(reason)).await;
        assert!(
            matches!(result, Err(OkfError::LimitExceeded { .. })),
            "{reason:?}: {result:?}"
        );
    }
    // A path that is no attachment, a missing attachment, an unknown catalog.
    for (catalog, path, want) in [
        ("pg", "/a.md", "InvalidPath"),
        ("pg", "/a.files/none.txt", "NotFound"),
        ("nowhere", "/a.files/pic.txt", "CatalogNotSelected"),
    ] {
        let result = run_start(
            &w,
            &w.admin,
            Ask {
                reason: "r",
                aim: Aim::Path { catalog, path },
            },
        )
        .await;
        let kind = result.as_ref().err().map(OkfError::kind);
        assert_eq!(kind, Some(want), "{catalog} {path}: {result:?}");
    }

    assert_eq!(everything(&w).await, before);
}

#[tokio::test(flavor = "multi_thread")]
async fn two_runs_of_one_request_at_once_notify_once() {
    let w = world().await;
    let app = &w.fx.test.app;
    let id = uuid::Uuid::new_v4();
    attachment_purges::create(
        app.accounts().executor(),
        &attachment_purges::NewRequest {
            id,
            actor: &w.admin,
            reason: "court order 7",
            digest: digest_of(PIC),
            scope: attachment_purges::Scope::Digest {
                stores: app.stores().all().await.expect("stores"),
            },
        },
        chrono::Utc::now(),
    )
    .await
    .expect("record the request");

    let (a, b) = tokio::time::timeout(Duration::from_secs(120), async {
        tokio::join!(Box::pin(drive(app, id)), Box::pin(drive(app, id)))
    })
    .await
    .expect("both runs finish");
    a.expect("first");
    b.expect("second");

    assert_eq!(
        entries(app.accounts().executor(), "attachment.admin_purged")
            .await
            .len(),
        3
    );
    let mails: i64 = account_count(
        &w,
        "SELECT count(*) FROM apalis.jobs \
         WHERE convert_from(job, 'UTF8')::jsonb -> 'mail' ->> 'subject' \
               LIKE 'An operator removed attachments%'",
    )
    .await;
    assert_eq!(mails, 3);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_stored_actor_round_trips_and_keeps_no_address() {
    let w = world().await;
    let id = uuid::Uuid::new_v4();
    let mut actor = w.admin.clone();
    actor.ip = Some("192.0.2.7".parse().expect("an address"));
    attachment_purges::create(
        w.fx.test.app.accounts().executor(),
        &attachment_purges::NewRequest {
            id,
            actor: &actor,
            reason: "court order 7",
            digest: digest_of(PIC),
            scope: attachment_purges::Scope::Digest { stores: Vec::new() },
        },
        chrono::Utc::now(),
    )
    .await
    .expect("record the request");

    let found = attachment_purges::find(w.fx.test.app.accounts().executor(), id)
        .await
        .expect("find")
        .expect("known");

    assert_eq!(found.actor, w.admin);
    assert_eq!(found.reason, "court order 7");
    assert_eq!(found.digest, digest_of(PIC));
    let stored: String =
        sqlx::query_scalar("SELECT actor::text FROM attachment_admin_purges WHERE id = $1")
            .bind(id)
            .fetch_one(w.fx.test.app.accounts().executor())
            .await
            .expect("the stored actor");
    assert!(!stored.contains("192.0.2.7"), "{stored}");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_resume_task_finishes_old_open_requests_and_leaves_young_ones() {
    let w = world().await;
    let app = &w.fx.test.app;
    let id = uuid::Uuid::new_v4();
    attachment_purges::create(
        app.accounts().executor(),
        &attachment_purges::NewRequest {
            id,
            actor: &w.admin,
            reason: "court order 7",
            digest: digest_of(PIC),
            scope: attachment_purges::Scope::Digest {
                stores: app.stores().all().await.expect("stores"),
            },
        },
        chrono::Utc::now(),
    )
    .await
    .expect("record the request");

    // Young: left to the run that made it.
    crate::housekeeping::run(crate::housekeeping::Task::ResumeAdminPurges, app)
        .await
        .expect("the task");
    assert!(is_live(&manifest_in(&w, "pg").await));

    sqlx::query("UPDATE attachment_admin_purges SET created_at = created_at - interval '1 hour'")
        .execute(app.accounts().executor())
        .await
        .expect("age it");
    crate::housekeeping::run(crate::housekeeping::Task::ResumeAdminPurges, app)
        .await
        .expect("the task");

    for name in ["pg", "pg2", "far"] {
        assert!(matches!(
            manifest_in(&w, name).await,
            Manifest::Purged { .. }
        ));
    }
    let progress = attachment_purges::progress(app.accounts().executor(), id)
        .await
        .expect("progress")
        .expect("known");
    assert!(progress.completed);
}

#[test]
fn the_resume_task_is_a_cluster_job_every_five_minutes() {
    use crate::housekeeping::Task;
    assert_eq!(Task::ResumeAdminPurges.as_str(), "resume_admin_purges");
    assert!(Task::ResumeAdminPurges.runs_on_cluster());
    assert!(!Task::ResumeAdminPurges.runs_per_store());
    assert_eq!(Task::ResumeAdminPurges.cadence(), Duration::from_secs(300));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_admin_purge_needs_no_unlock_while_unlocks_are_required() {
    let w = world().await;
    crate::mcp::testing::require_unlock(&w.fx.test).await;

    let outcome = run_start(&w, &w.admin, ask_digest("court order 7"))
        .await
        .expect("the purge");

    assert!(outcome.progress.completed);
    assert_eq!(outcome.catalog_count, 3);
    assert!(matches!(
        manifest_in(&w, "pg").await,
        Manifest::Purged { .. }
    ));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_catalog_known_only_through_an_intent_becomes_a_target() {
    use crate::attachments::store::{body_from_bytes, AttachmentStore as _, ObjectKey};

    let w = world().await;
    let (pg2_id, store) = where_is(&w, "pg2").await;
    let digest = digest_of(OTHER);
    let db = w.fx.test.app.store_db(&store).await.expect("the store");
    let memory = w.fx.presigned_memory_bucket().await;
    // A finalized intent naming bytes no blob row holds: what a crash between
    // promotion and the staging commit leaves, with the object under its
    // content key and under `tmp/{id}` (two versions each).
    let upload: uuid::Uuid = sqlx::query_scalar(
        "INSERT INTO attachment_uploads (id, catalog_id, sha256, finalized_at, created_at) \
         VALUES (gen_random_uuid(), $1, $2, now(), now()) RETURNING id",
    )
    .bind(pg2_id)
    .bind(digest.as_bytes().as_slice())
    .fetch_one(db.executor())
    .await
    .expect("seed the intent");
    let row = crate::store::catalogs::row_by_id(w.fx.test.app.accounts().executor(), pg2_id)
        .await
        .expect("row")
        .expect("pg2");
    let bucket = crate::attachments::ingest::BucketHandle::open(&w.fx.test.app, &row)
        .await
        .expect("the bucket");
    let keys = [
        ObjectKey::blob(&bucket.prefix, pg2_id, &digest),
        ObjectKey::tmp(&bucket.prefix, upload),
    ];
    for key in &keys {
        for _ in 0..2 {
            memory
                .put_stream(key, body_from_bytes(bytes::Bytes::from_static(b"x")), 10)
                .await
                .expect("put");
        }
    }

    let outcome = run_start(
        &w,
        &w.admin,
        Ask {
            reason: "court order 9",
            aim: Aim::Digest(digest),
        },
    )
    .await
    .expect("the purge");

    assert!(outcome.progress.completed);
    assert_eq!(outcome.progress.targets, 1);
    assert_eq!(outcome.catalogs[0].catalog, "pg2");
    let left: i64 = sqlx::query_scalar("SELECT count(*) FROM attachment_uploads WHERE sha256 = $1")
        .bind(digest.as_bytes().as_slice())
        .fetch_one(db.executor())
        .await
        .expect("count");
    assert_eq!(left, 0);
    for key in &keys {
        assert_eq!(
            memory.head(key).await.expect("head"),
            None,
            "no version of {key:?} remains"
        );
    }
    // The other catalogs' bytes are untouched.
    assert!(is_live(&manifest_in(&w, "pg").await));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_path_purge_resumed_after_a_crash_uses_the_recorded_digest() {
    let w = world().await;
    let app = &w.fx.test.app;
    let (pg_id, store) = where_is(&w, "pg").await;
    // The request is recorded (path resolved to PIC's digest) and the process
    // dies before the purge.
    let id = uuid::Uuid::new_v4();
    attachment_purges::create(
        app.accounts().executor(),
        &attachment_purges::NewRequest {
            id,
            actor: &w.admin,
            reason: "court order 8",
            digest: digest_of(PIC),
            scope: attachment_purges::Scope::Path {
                catalog_id: pg_id,
                store,
                path: format!("/{PATH}"),
            },
        },
        chrono::Utc::now(),
    )
    .await
    .expect("record the request");
    // The path is then replaced with different bytes.
    publish_pic(&w.fx.ctx, OTHER).await;

    let outcome = drive(app, id).await.expect("resume");

    assert!(outcome.progress.completed);
    assert_eq!(outcome.catalog_count, 1);
    // The new attachment is live; the original bytes are gone from history.
    let live = manifest_in(&w, "pg").await;
    assert!(matches!(&live, Manifest::Live { sha256, .. } if *sha256 == digest_of(OTHER)));
    assert_eq!(outcome.catalogs[0].path_count, 1);
    // The other catalogs were not part of the request.
    assert!(is_live(&manifest_in(&w, "pg2").await));
}
