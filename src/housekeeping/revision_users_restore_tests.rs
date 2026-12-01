//! Catalog migrations 0007 and 0008 on a key that went from user A to user B
//! and back to A (issue #1308): 0007 clears A's early revisions with the
//! wrong ones, 0008 gives A's back and nothing else. Also what both
//! migrations log: a count, no identity.
//!
//! The migrations' files run by hand against a store whose history rows for
//! 0003 and 0004 the tests date, as in `revision_users_recredit_tests`.

use chrono::{Duration, Utc};
use tracing::instrument::WithSubscriber;

use super::revision_users_recredit_tests::{
    date_history, revision_credited, run_migration, MIGRATION,
};
use super::revision_users_tests::{app, assign, people, store, user_id};
use super::*;
use crate::db::{test_db_account_layout, TEST_USER};
use crate::invalidate::store_feed_tests::catalog_on;
use crate::labels::DisplayName;
use crate::store::audit::AuditActor;
use crate::store::users::{self, NewUser};
use crate::telemetry::subscriber::capture::Capture;

/// The migration under test.
const RESTORE: &str = include_str!("../../migrations/catalog/0008_revisions_user_restore_aba.sql");

/// What 0007 logs for `count` revisions.
fn cleared_message(count: u32) -> String {
    format!(
        "migration 0007 set back the person of {count} revisions credited by 0004 before their key was assigned"
    )
}

/// What 0008 logs for `count` revisions.
fn restored_message(count: u32) -> String {
    format!(
        "migration 0008 gave back the person of {count} revisions that 0007 set back although their key held the same user when they were made and when 0004 ran"
    )
}

async fn run_restore(pool: &sqlx::PgPool) {
    sqlx::raw_sql(RESTORE).execute(pool).await.unwrap();
}

/// Runs `migration` on `pool` and returns the server notices it raised, as
/// the lines sqlx logs for them (`sqlx::postgres::notice`).
async fn notices(pool: &sqlx::PgPool, migration: &'static str) -> Vec<String> {
    let capture = Capture::default();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(capture.clone())
        .with_ansi(false)
        .finish();
    // `with_subscriber` follows the future across the runtime's threads,
    // which a thread-local default would not.
    let dispatch = crate::test_tracing::keep_alive(subscriber);
    run_sql(pool, migration).with_subscriber(dispatch).await;
    capture
        .text()
        .lines()
        .filter(|line| line.contains("sqlx::postgres::notice"))
        .map(str::to_string)
        .collect()
}

async fn run_sql(pool: &sqlx::PgPool, sql: &'static str) {
    sqlx::raw_sql(sql).execute(pool).await.unwrap();
}

/// A store with three users and the key histories the tests need.
struct Fixture {
    db: crate::db::pg_support::TestDb,
    main: CatalogDb,
    catalog: i64,
    alice: String,
    bob: String,
}

/// The A to B to A key `k-aba`, a key that stayed `k-stable`, and the
/// revisions each made, all credited to alice as 0004 would (every key's
/// owner when it ran was alice). 0003 ran an hour ago, 0004 a minute later.
async fn fixture() -> Fixture {
    let db = test_db_account_layout().await;
    let app = app(&db).await;
    let main = app.stores().get(&store("main")).await.unwrap();
    let catalog = catalog_on(app.stores(), &db.pool, "restore", None).await.id;
    users::create(
        &db.pool,
        &NewUser {
            name: "bob",
            display_name: &DisplayName::default(),
        },
        &AuditActor::cli(),
        Utc::now(),
    )
    .await
    .unwrap();
    let alice = user_id(&db.pool, TEST_USER).await;
    let bob = user_id(&db.pool, "bob").await;
    let column_added = Utc::now() - Duration::hours(1);
    date_history(&db.pool, column_added, column_added + Duration::minutes(1)).await;
    let before = |hours: i64| column_added - Duration::hours(hours);
    for key in ["k-aba", "k-stable"] {
        keys::insert_legacy_test_key(&db.pool, key, keys::Access::Write, key, Utc::now()).await;
    }
    // k-aba: alice, then bob, then alice again, all before 0004 ran.
    assign(&db.pool, "k-aba", TEST_USER, before(30)).await;
    assign(&db.pool, "k-aba", "bob", before(20)).await;
    assign(&db.pool, "k-aba", TEST_USER, before(5)).await;
    // Before any assignment: nobody held the key.
    revision_credited(&main, catalog, "k-aba", "rev-aba-none", before(40), &alice).await;
    // Alice held it (the first time).
    revision_credited(&main, catalog, "k-aba", "rev-aba-first", before(25), &alice).await;
    // Bob held it: 0004 credited alice wrongly.
    revision_credited(&main, catalog, "k-aba", "rev-aba-bob", before(10), &alice).await;
    // Alice held it from the start, with no later assignment: 0007 skips it.
    assign(&db.pool, "k-stable", TEST_USER, before(20)).await;
    revision_credited(&main, catalog, "k-stable", "rev-stable", before(10), &alice).await;
    Fixture {
        db,
        main,
        catalog,
        alice,
        bob,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn migration_0007_clears_the_early_revisions_of_a_key_that_went_a_to_b_to_a() {
    // Arrange
    let fixture = fixture().await;

    // Act
    run_migration(&fixture.db.pool).await;

    // Assert: every revision before the key's last assignment is cleared,
    // the right one (alice's, first time) with the wrong ones; this is the
    // documented limit of 0007's time-only rule.
    assert_eq!(
        people(&fixture.main, fixture.catalog).await,
        [
            ("rev-aba-bob".to_string(), None),
            ("rev-aba-first".to_string(), None),
            ("rev-aba-none".to_string(), None),
            ("rev-stable".to_string(), Some(fixture.alice.clone())),
        ]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn migration_0008_gives_back_only_what_0004_credited_rightly() {
    // Arrange: 0007 has run.
    let fixture = fixture().await;
    run_migration(&fixture.db.pool).await;

    // Act
    run_restore(&fixture.db.pool).await;
    let once = people(&fixture.main, fixture.catalog).await;
    run_restore(&fixture.db.pool).await;

    // Assert: alice's revision made while she held the key the first time is
    // hers again; the one made while bob held it and the one made before any
    // holder stay null; a rerun changes nothing.
    assert_eq!(
        once,
        [
            ("rev-aba-bob".to_string(), None),
            ("rev-aba-first".to_string(), Some(fixture.alice.clone())),
            ("rev-aba-none".to_string(), None),
            ("rev-stable".to_string(), Some(fixture.alice.clone())),
        ]
    );
    assert_eq!(people(&fixture.main, fixture.catalog).await, once);
}

#[tokio::test(flavor = "multi_thread")]
async fn migration_0008_changes_nothing_for_a_key_a_to_b_and_for_a_revision_with_a_person() {
    // Arrange: k-ab went from alice to bob; a revision of k-aba made after
    // 0003 carries bob, recorded at publish time.
    let fixture = fixture().await;
    let column_added = Utc::now() - Duration::hours(1);
    let before = |hours: i64| column_added - Duration::hours(hours);
    keys::insert_legacy_test_key(
        &fixture.db.pool,
        "k-ab",
        keys::Access::Write,
        "k",
        Utc::now(),
    )
    .await;
    assign(&fixture.db.pool, "k-ab", TEST_USER, before(20)).await;
    assign(&fixture.db.pool, "k-ab", "bob", before(5)).await;
    revision_credited(
        &fixture.main,
        fixture.catalog,
        "k-ab",
        "rev-ab",
        before(10),
        &fixture.alice,
    )
    .await;
    revision_credited(
        &fixture.main,
        fixture.catalog,
        "k-aba",
        "rev-pub",
        column_added + Duration::seconds(10),
        &fixture.bob,
    )
    .await;
    run_migration(&fixture.db.pool).await;
    let cleared = people(&fixture.main, fixture.catalog).await;

    // Act
    run_restore(&fixture.db.pool).await;

    // Assert: the rows still null are not credited again, and the only one
    // that changed is the A to B to A key's first-era revision.
    let after = people(&fixture.main, fixture.catalog).await;
    let changed: Vec<&str> = cleared
        .iter()
        .zip(&after)
        .filter(|(was, now)| was != now)
        .map(|(_, now)| now.0.as_str())
        .collect();
    assert_eq!(changed, ["rev-aba-first"]);
    assert!(after.contains(&("rev-ab".to_string(), None)));
    assert!(after.contains(&("rev-pub".to_string(), Some(fixture.bob.clone()))));
}

#[tokio::test(flavor = "multi_thread")]
async fn migration_0008_does_not_credit_a_user_whose_audit_identity_was_forgotten() {
    // Arrange: k-erased went carol, bob, carol; carol's revision was cleared
    // by 0007; then carol is deleted, which forgets her in the audit log.
    let fixture = fixture().await;
    users::create(
        &fixture.db.pool,
        &NewUser {
            name: "carol",
            display_name: &DisplayName::default(),
        },
        &AuditActor::cli(),
        Utc::now(),
    )
    .await
    .unwrap();
    let carol = user_id(&fixture.db.pool, "carol").await;
    let column_added = Utc::now() - Duration::hours(1);
    let before = |hours: i64| column_added - Duration::hours(hours);
    keys::insert_legacy_test_key(
        &fixture.db.pool,
        "k-erased",
        keys::Access::Write,
        "e",
        Utc::now(),
    )
    .await;
    assign(&fixture.db.pool, "k-erased", "carol", before(30)).await;
    assign(&fixture.db.pool, "k-erased", "bob", before(20)).await;
    assign(&fixture.db.pool, "k-erased", "carol", before(5)).await;
    revision_credited(
        &fixture.main,
        fixture.catalog,
        "k-erased",
        "rev-erased",
        before(25),
        &carol,
    )
    .await;
    run_migration(&fixture.db.pool).await;
    users::delete_on(
        &fixture.db.pool,
        "carol",
        users::DeleteOptions::default(),
        &AuditActor::cli(),
        Utc::now(),
    )
    .await
    .unwrap();

    // Act
    run_restore(&fixture.db.pool).await;

    // Assert
    let after = people(&fixture.main, fixture.catalog).await;
    assert!(
        after.contains(&("rev-erased".to_string(), None)),
        "{after:?}"
    );
    // The live user's revision is still given back.
    assert!(after.contains(&("rev-aba-first".to_string(), Some(fixture.alice.clone()))));
}

#[tokio::test(flavor = "multi_thread")]
async fn the_warnings_carry_a_count_and_nothing_else() {
    // Arrange
    let fixture = fixture().await;
    let identifiers = [
        TEST_USER.to_string(),
        "bob".to_string(),
        "k-aba".to_string(),
        "k-stable".to_string(),
        fixture.alice.clone(),
        fixture.bob.clone(),
    ];

    // Act
    let cleared = notices(&fixture.db.pool, MIGRATION).await;
    let cleared_again = notices(&fixture.db.pool, MIGRATION).await;
    let restored = notices(&fixture.db.pool, RESTORE).await;
    let restored_again = notices(&fixture.db.pool, RESTORE).await;

    // Assert: one warning each, ending in the exact message with the count
    // (3 cleared, 1 given back), and none when there is nothing to report.
    assert_eq!(cleared.len(), 1, "{cleared:?}");
    assert!(cleared[0].contains("WARN"), "{}", cleared[0]);
    assert!(cleared[0].ends_with(&cleared_message(3)), "{}", cleared[0]);
    assert_eq!(restored.len(), 1, "{restored:?}");
    assert!(restored[0].contains("WARN"), "{}", restored[0]);
    assert!(
        restored[0].ends_with(&restored_message(1)),
        "{}",
        restored[0]
    );
    assert!(cleared_again.is_empty(), "{cleared_again:?}");
    assert!(restored_again.is_empty(), "{restored_again:?}");
    for line in cleared.iter().chain(&restored) {
        for identifier in &identifiers {
            assert!(
                !line.contains(identifier.as_str()),
                "{identifier} in {line}"
            );
        }
        assert!(!line.contains('@'), "{line}");
    }
}
