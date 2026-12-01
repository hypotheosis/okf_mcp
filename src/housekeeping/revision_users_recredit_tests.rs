//! Catalog migration 0007 (issue #1242): it sets back the persons 0004
//! credited to a key's owner for revisions made before the key was given to
//! that owner, and nothing else. The tests run the migration's file by hand
//! against a store whose history rows for 0003 and 0004 they date, then run
//! the revision-user backfill (issue #1054) to see what it does with the
//! result.

use chrono::{DateTime, Duration, Utc};

use super::revision_users_tests::{
    app, assign, key_of, made_at, people, revisions, second_store, some, store, user_id,
};
use super::*;
use crate::db::{test_db, test_db_account_layout, TEST_USER};
use crate::invalidate::store_feed_tests::catalog_on;
use crate::labels::DisplayName;
use crate::store::audit::AuditActor;
use crate::store::revision_users::{self, backfill};
use crate::store::users::{self, NewUser};

/// The migration under test.
pub(super) const MIGRATION: &str =
    include_str!("../../migrations/catalog/0007_revisions_user_recredit.sql");

/// Dates the history rows of 0003 (the column added) and 0004 (the
/// backfill) in the store whose history `pool` reaches.
pub(super) async fn date_history(
    pool: &sqlx::PgPool,
    column_added: DateTime<Utc>,
    backfilled: DateTime<Utc>,
) {
    for (version, at) in [(3_i64, column_added), (4, backfilled)] {
        sqlx::query("UPDATE catalog._sqlx_migrations SET installed_on = $2 WHERE version = $1")
            .bind(version)
            .bind(at)
            .execute(pool)
            .await
            .unwrap();
    }
}

/// Sets what 0004 (or a publish) wrote on revision `path`.
pub(super) async fn credit(db: &CatalogDb, path: &str, person: &str) {
    sqlx::query("UPDATE catalog.revisions SET user_id = $2 WHERE path = $1")
        .bind(path)
        .bind(person)
        .execute(db.executor())
        .await
        .unwrap();
}

/// One revision `path` of `key`, made at `at` and credited to `person`.
pub(super) async fn revision_credited(
    db: &CatalogDb,
    catalog: i64,
    key: &str,
    path: &str,
    at: DateTime<Utc>,
    person: &str,
) {
    revisions(db, catalog, Some(key), &[path], None).await;
    made_at(db, path, at).await;
    credit(db, path, person).await;
}

/// The operator's measuring query, as `docs/operations.md` prints it.
fn documented_query() -> &'static str {
    const DOC: &str = include_str!("../../docs/operations.md");
    let from = DOC
        .find("SELECT count(*) AS revisions_to_set_back")
        .expect("the measuring query is in the operations guide");
    let len = DOC[from..]
        .find("```")
        .expect("the query's code block ends");
    &DOC[from..from + len]
}

/// What the documented query counts now.
async fn to_set_back(pool: &sqlx::PgPool) -> i64 {
    sqlx::query_scalar(documented_query())
        .fetch_one(pool)
        .await
        .unwrap()
}

pub(super) async fn run_migration(pool: &sqlx::PgPool) {
    sqlx::raw_sql(MIGRATION).execute(pool).await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn only_what_0004_credited_before_the_keys_assignment_is_set_back() {
    // Arrange: the column was added `column_added`, 0004 ran a minute later.
    // Every key's owner is the one 0004 saw.
    let db = test_db_account_layout().await;
    let app = app(&db).await;
    let main = app.stores().get(&store("main")).await.unwrap();
    let catalog = catalog_on(app.stores(), &db.pool, "recredit", None)
        .await
        .id;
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
    let backfilled = column_added + Duration::minutes(1);
    date_history(&db.pool, column_added, backfilled).await;
    let before = |hours: i64| column_added - Duration::hours(hours);
    for key in ["k-late", "k-moved", "k-stable", "k-pub", "k-after"] {
        keys::insert_legacy_test_key(&db.pool, key, keys::Access::Write, key, Utc::now()).await;
    }
    // k-late had no user when it published, and was given alice afterwards.
    assign(&db.pool, "k-late", TEST_USER, before(5)).await;
    revision_credited(&main, catalog, "k-late", "rev-late", before(10), &alice).await;
    // k-moved was alice's, then bob's: 0004 credited bob for alice's edit.
    assign(&db.pool, "k-moved", TEST_USER, before(20)).await;
    assign(&db.pool, "k-moved", "bob", before(5)).await;
    revision_credited(&main, catalog, "k-moved", "rev-moved", before(10), &bob).await;
    // k-stable was alice's before the revision: 0004 was right.
    assign(&db.pool, "k-stable", TEST_USER, before(20)).await;
    revision_credited(&main, catalog, "k-stable", "rev-stable", before(10), &alice).await;
    // k-never has no assignment entry at all.
    key_of(&db.pool, "k-never", &alice).await;
    revision_credited(&main, catalog, "k-never", "rev-never", before(10), &alice).await;
    // k-pub was bob's, and was given to alice after bob's revision, which
    // was made after the column existed: bob was recorded at publish time.
    assign(&db.pool, "k-pub", "bob", before(20)).await;
    assign(
        &db.pool,
        "k-pub",
        TEST_USER,
        column_added + Duration::seconds(30),
    )
    .await;
    revision_credited(
        &main,
        catalog,
        "k-pub",
        "rev-pub",
        column_added + Duration::seconds(10),
        &bob,
    )
    .await;
    // k-after was alice's before the revision, and is bob's since 0004 ran.
    assign(&db.pool, "k-after", TEST_USER, before(20)).await;
    revision_credited(&main, catalog, "k-after", "rev-after", before(10), &alice).await;
    assign(&db.pool, "k-after", "bob", backfilled + Duration::hours(1)).await;

    // Act
    let counted = to_set_back(&db.pool).await;
    run_migration(&db.pool).await;
    let once = people(&main, catalog).await;
    run_migration(&db.pool).await;

    // Assert: only the two revisions 0004 credited to someone not yet holding
    // the key are null; a rerun changes nothing.
    assert_eq!(
        once,
        [
            ("rev-after".to_string(), some(&alice)),
            ("rev-late".to_string(), None),
            ("rev-moved".to_string(), None),
            ("rev-never".to_string(), some(&alice)),
            ("rev-pub".to_string(), some(&bob)),
            ("rev-stable".to_string(), some(&alice)),
        ]
    );
    assert_eq!(people(&main, catalog).await, once);
    assert_eq!(counted, 2, "the documented query counts the two");
    assert_eq!(to_set_back(&db.pool).await, 0);

    // The backfill leaves the two null: they are older than their key's last
    // assignment, and it still fills a null revision it may credit.
    revisions(&main, catalog, Some("k-stable"), &["rev-fill"], None).await;
    made_at(&main, "rev-fill", before(9)).await;
    backfill(&main, app.accounts(), revision_users::BATCH, LIMITS)
        .await
        .unwrap();
    let after = people(&main, catalog).await;
    let of = |path: &str| {
        after
            .iter()
            .find(|(name, _)| name == path)
            .map(|(_, person)| person.clone())
            .unwrap()
    };
    assert_eq!(of("rev-late"), None);
    assert_eq!(of("rev-moved"), None);
    assert_eq!(of("rev-fill"), some(&alice));
    assert_eq!(of("rev-pub"), some(&bob));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_store_with_no_account_tables_is_not_touched() {
    // Arrange: a store on a database of its own, with a person on a revision
    // older than the column and a history that says 0004 ran after it.
    let db = test_db().await;
    let app = app(&db).await;
    let (other, catalog) = second_store(&db, &app).await;
    let alice = user_id(&db.pool, TEST_USER).await;
    let column_added = Utc::now() - Duration::hours(1);
    date_history(
        other.pool(),
        column_added,
        column_added + Duration::minutes(1),
    )
    .await;
    revision_credited(
        &other,
        catalog,
        "k-x",
        "rev-a",
        column_added - Duration::hours(2),
        &alice,
    )
    .await;

    // Act
    run_migration(other.pool()).await;

    // Assert
    assert_eq!(
        people(&other, catalog).await,
        [("rev-a".to_string(), some(&alice))]
    );
}
