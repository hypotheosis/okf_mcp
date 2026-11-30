//! The revision-user backfill (issue #1054) on stores of their own: what it
//! fills, what it leaves null, that a rerun changes nothing, that its
//! batches are bounded, and that an unreachable store is skipped.
//!
//! The stores are `host` stores on databases of their own
//! (`TestDb::extra_store_database`), so the tests mean the same in both
//! `OKF_TEST_STORE` modes.

use std::sync::Arc;

use super::*;
use crate::clock::SystemClock;
use crate::config::Config;
use crate::db::pg_support::TestDb;
use crate::db::{test_db, TEST_USER};
use crate::invalidate::store_feed_tests::{add_store, catalog_on};
use crate::labels::DisplayName;
use crate::mcp::testing::local_metrics;
use crate::store::audit::AuditActor;
use crate::store::revision_users::{backfill, Batch, Report};
use crate::store::users::{self, NewUser};

/// An app over the test's account database.
pub(super) async fn app(db: &TestDb) -> Arc<App> {
    let (_provider, metrics, _registry) = local_metrics();
    let pool = crate::db::connect(&db.url, 5).await.unwrap();
    App::load_with_metrics(pool, Config::default(), Arc::new(SystemClock), metrics)
        .await
        .unwrap()
}

pub(super) fn store(name: &str) -> StoreName {
    StoreName::parse(name).unwrap()
}

/// The id of the user called `name`.
pub(super) async fn user_id(pool: &sqlx::PgPool, name: &str) -> String {
    sqlx::query_scalar("SELECT id FROM users WHERE name = $1")
        .bind(name)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// Gives key `key` (a legacy key with no owner) to the user `owner`.
pub(super) async fn key_of(pool: &sqlx::PgPool, key: &str, owner: &str) {
    keys::insert_legacy_test_key(pool, key, keys::Access::Write, key, Utc::now()).await;
    sqlx::query("UPDATE api_keys SET user_id = $1 WHERE id = $2")
        .bind(owner)
        .bind(key)
        .execute(pool)
        .await
        .unwrap();
}

/// Publishes (by SQL) one revision per path in `paths` on `catalog_id`,
/// through one changeset of key id `key_id` (`None`: no changeset, as an
/// import), each with `person` already recorded when given.
pub(super) async fn revisions(
    db: &CatalogDb,
    catalog_id: i64,
    key_id: Option<&str>,
    paths: &[&str],
    person: Option<&str>,
) {
    let changeset: Option<i64> = match key_id {
        None => None,
        Some(key) => Some(
            sqlx::query_scalar(
                "INSERT INTO catalog.changesets (catalog_id, key_id, actor, state, created_at, \
                 updated_at) VALUES ($1, $2, 'a', 'published', now(), now()) RETURNING id",
            )
            .bind(catalog_id)
            .bind(key)
            .fetch_one(db.executor())
            .await
            .unwrap(),
        ),
    };
    for path in paths {
        sqlx::query(
            "INSERT INTO catalog.revisions (catalog_id, path, revision, op, executable, actor, \
             changeset_id, message, created_at, user_id) \
             VALUES ($1, $2, 1, 'create', false, 'a', $3, 'm', now(), $4)",
        )
        .bind(catalog_id)
        .bind(path)
        .bind(changeset)
        .bind(person)
        .execute(db.executor())
        .await
        .unwrap();
    }
}

/// `(path, user_id)` of the revisions this test inserted (not the
/// catalog's own import), by path.
pub(super) async fn people(db: &CatalogDb, catalog_id: i64) -> Vec<(String, Option<String>)> {
    sqlx::query_as(
        "SELECT path, user_id FROM catalog.revisions \
         WHERE catalog_id = $1 AND path LIKE 'rev-%' ORDER BY path",
    )
    .bind(catalog_id)
    .fetch_all(db.executor())
    .await
    .unwrap()
}

/// A second store holding a catalog, and its handle.
pub(super) async fn second_store(db: &TestDb, app: &App) -> (CatalogDb, i64) {
    let name = store("shared-1");
    add_store(db, name.as_str()).await;
    let catalog = catalog_on(app.stores(), &db.pool, "elsewhere", Some(&name)).await;
    (app.stores().get(&name).await.unwrap(), catalog.id)
}

/// Sets the time revision `path` was made, so a test orders it against an
/// assignment exactly.
pub(super) async fn made_at(db: &CatalogDb, path: &str, at: DateTime<Utc>) {
    sqlx::query("UPDATE catalog.revisions SET created_at = $2 WHERE path = $1")
        .bind(path)
        .bind(at)
        .execute(db.executor())
        .await
        .unwrap();
}

/// Gives key `key` to user `name` at `at`, as `okf-mcp key assign` does
/// (which writes the `key.user_assigned` audit entry the backfill reads).
pub(super) async fn assign(pool: &sqlx::PgPool, key: &str, name: &str, at: DateTime<Utc>) {
    keys::assign_user_by_id(pool, key, name, &AuditActor::cli(), at)
        .await
        .unwrap();
}

pub(super) fn some(id: &str) -> Option<String> {
    Some(id.to_string())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_non_main_stores_revisions_get_the_user_of_their_key() {
    // Arrange: key `k-alice` is alice's, `k-orphan` has no user, `k-gone`
    // is no key at all; the store is not `main`, so 0004 never saw it.
    let db = test_db().await;
    let app = app(&db).await;
    let (other, catalog) = second_store(&db, &app).await;
    let alice = user_id(&db.pool, TEST_USER).await;
    key_of(&db.pool, "k-alice", &alice).await;
    keys::insert_legacy_test_key(&db.pool, "k-orphan", keys::Access::Write, "o", Utc::now()).await;
    revisions(&other, catalog, Some("k-alice"), &["rev-a", "rev-b"], None).await;
    revisions(&other, catalog, Some("k-orphan"), &["rev-c"], None).await;
    revisions(&other, catalog, Some("k-gone"), &["rev-d"], None).await;
    revisions(&other, catalog, None, &["rev-e"], None).await;
    revisions(
        &other,
        catalog,
        Some("k-alice"),
        &["rev-f"],
        Some("someone-else"),
    )
    .await;

    // Act
    let report = backfill(&other, app.accounts(), revision_users::BATCH, LIMITS)
        .await
        .unwrap();

    // Assert: only alice's unset revisions changed.
    assert_eq!(
        report,
        Report {
            updated: 2,
            batches: 1
        }
    );
    assert_eq!(
        people(&other, catalog).await,
        [
            ("rev-a".to_string(), some(&alice)),
            ("rev-b".to_string(), some(&alice)),
            ("rev-c".to_string(), None),
            ("rev-d".to_string(), None),
            ("rev-e".to_string(), None),
            ("rev-f".to_string(), some("someone-else")),
        ]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_console_session_resolves_by_name_and_an_unknown_name_stays_null() {
    // Arrange: `session:test-user` and `session:bob` name users that exist;
    // `session:nobody` names none; a user with a name that merely starts the
    // same as another's is not matched by prefix.
    let db = test_db().await;
    let app = app(&db).await;
    let (other, catalog) = second_store(&db, &app).await;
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
    revisions(&other, catalog, Some("session:test-user"), &["rev-a"], None).await;
    revisions(&other, catalog, Some("session:bob"), &["rev-b"], None).await;
    revisions(&other, catalog, Some("session:nobody"), &["rev-c"], None).await;
    revisions(&other, catalog, Some("session:bo"), &["rev-d"], None).await;
    revisions(&other, catalog, Some("session:"), &["rev-e"], None).await;

    // Act
    backfill(&other, app.accounts(), revision_users::BATCH, LIMITS)
        .await
        .unwrap();

    // Assert
    assert_eq!(
        people(&other, catalog).await,
        [
            ("rev-a".to_string(), some(&alice)),
            ("rev-b".to_string(), some(&bob)),
            ("rev-c".to_string(), None),
            ("rev-d".to_string(), None),
            ("rev-e".to_string(), None),
        ]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_name_reused_after_a_deletion_is_not_credited_with_the_old_users_edits() {
    // Arrange: dave edits from the console, is deleted, and a different
    // person is created under the name; then the new dave edits too.
    let db = test_db().await;
    let app = app(&db).await;
    let (other, catalog) = second_store(&db, &app).await;
    let display_name = DisplayName::default();
    let new_dave = || NewUser {
        name: "dave",
        display_name: &display_name,
    };
    users::create(&db.pool, &new_dave(), &AuditActor::cli(), Utc::now())
        .await
        .unwrap();
    revisions(&other, catalog, Some("session:dave"), &["rev-old"], None).await;
    users::delete_on(
        &db.pool,
        "dave",
        users::DeleteOptions::default(),
        &AuditActor::cli(),
        Utc::now(),
    )
    .await
    .unwrap();
    users::create(&db.pool, &new_dave(), &AuditActor::cli(), Utc::now())
        .await
        .unwrap();
    let successor = user_id(&db.pool, "dave").await;
    revisions(&other, catalog, Some("session:dave"), &["rev-new"], None).await;

    // Act
    backfill(&other, app.accounts(), revision_users::BATCH, LIMITS)
        .await
        .unwrap();

    // Assert: the revision made before the successor existed stays null.
    assert_eq!(
        people(&other, catalog).await,
        [
            ("rev-new".to_string(), some(&successor)),
            ("rev-old".to_string(), None),
        ]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_second_run_changes_nothing() {
    // Arrange: one run has filled what it can.
    let db = test_db().await;
    let app = app(&db).await;
    let (other, catalog) = second_store(&db, &app).await;
    let alice = user_id(&db.pool, TEST_USER).await;
    key_of(&db.pool, "k-alice", &alice).await;
    revisions(&other, catalog, Some("k-alice"), &["rev-a"], None).await;
    revisions(&other, catalog, Some("session:nobody"), &["rev-b"], None).await;
    backfill(&other, app.accounts(), revision_users::BATCH, LIMITS)
        .await
        .unwrap();
    let once = people(&other, catalog).await;

    // Act
    let again = backfill(&other, app.accounts(), revision_users::BATCH, LIMITS)
        .await
        .unwrap();

    // Assert
    assert_eq!(again, Report::default());
    assert_eq!(people(&other, catalog).await, once);
}

#[tokio::test(flavor = "multi_thread")]
async fn batches_are_bounded_by_rows_and_keys() {
    // Arrange: five revisions of one key and one of another, two keys per
    // round and two revisions per statement.
    let db = test_db().await;
    let app = app(&db).await;
    let (other, catalog) = second_store(&db, &app).await;
    let alice = user_id(&db.pool, TEST_USER).await;
    key_of(&db.pool, "k-1", &alice).await;
    key_of(&db.pool, "k-2", &alice).await;
    key_of(&db.pool, "k-3", &alice).await;
    revisions(
        &other,
        catalog,
        Some("k-1"),
        &["rev-1", "rev-2", "rev-3", "rev-4", "rev-5"],
        None,
    )
    .await;
    revisions(&other, catalog, Some("k-2"), &["rev-6"], None).await;
    revisions(&other, catalog, Some("k-3"), &["rev-7"], None).await;

    // Act
    let report = backfill(&other, app.accounts(), Batch { keys: 2, rows: 2 }, LIMITS)
        .await
        .unwrap();

    // Assert: 2 + 2 + 1 for the first key, then one each: no statement set
    // more than two revisions, and every revision was reached across the
    // rounds of two keys.
    assert_eq!(
        report,
        Report {
            updated: 7,
            batches: 5
        }
    );
    assert!(people(&other, catalog)
        .await
        .iter()
        .all(|(_, user)| user.as_deref() == Some(alice.as_str())));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unreachable_store_is_skipped_and_its_job_fails_alone() {
    // Arrange: `main` and `shared-1` hold revisions; `shared-2`'s database
    // is dropped.
    let db = test_db().await;
    let app = app(&db).await;
    let (up, up_catalog) = second_store(&db, &app).await;
    let down = store("shared-2");
    let down_database = add_store(&db, down.as_str()).await;
    let alice = user_id(&db.pool, TEST_USER).await;
    key_of(&db.pool, "k-alice", &alice).await;
    revisions(&up, up_catalog, Some("k-alice"), &["rev-a"], None).await;
    // `AssertSqlSafe`: the name is the harness's own, quoted.
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "DROP DATABASE \"{down_database}\" WITH (FORCE)"
    )))
    .execute(&db.pool)
    .await
    .unwrap();

    // Act
    let skipped = run_on_store(Task::BackfillRevisionUsers, &down, &app).await;
    let done = run_on_store(Task::BackfillRevisionUsers, &store("shared-1"), &app).await;

    // Assert: the lost store's job failed (to be retried), the other's ran.
    assert!(skipped.is_err(), "{skipped:?}");
    done.unwrap();
    assert_eq!(
        people(&up, up_catalog).await,
        [("rev-a".to_string(), some(&alice))]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_backfill_statements_read_the_partial_index_of_unset_revisions() {
    // Arrange: a store with revisions of both kinds, and sequential scans
    // off so that a tiny table plans as a large one would.
    let db = test_db().await;
    let app = app(&db).await;
    let (other, catalog) = second_store(&db, &app).await;
    revisions(&other, catalog, Some("k-1"), &["rev-1"], None).await;
    revisions(&other, catalog, Some("k-1"), &["rev-2"], Some("someone")).await;
    let plan_of = |sql: &'static str, binds: u8| {
        let other = other.clone();
        async move {
            let mut tx = other.begin().await.unwrap();
            sqlx::query("SET LOCAL enable_seqscan = off")
                .execute(&mut tx)
                .await
                .unwrap();
            let explain = sqlx::AssertSqlSafe(format!("EXPLAIN {sql}"));
            let query = sqlx::query_scalar::<_, String>(explain);
            let rows: Vec<String> = if binds == 2 {
                query
                    .bind("")
                    .bind(10_i64)
                    .fetch_all(&mut tx)
                    .await
                    .unwrap()
            } else {
                query
                    .bind("k-1")
                    .bind("u")
                    .bind(10_i64)
                    .bind(Utc::now())
                    .fetch_all(&mut tx)
                    .await
                    .unwrap()
            };
            tx.rollback().await.unwrap();
            rows.join("\n")
        }
    };

    // Act
    let probe = plan_of(revision_users::NEXT_KEYS_SQL, 2).await;
    let update = plan_of(revision_users::SET_BATCH_SQL, 4).await;

    let assigned = {
        let mut tx = db.pool.begin().await.unwrap();
        sqlx::query("SET LOCAL enable_seqscan = off")
            .execute(&mut *tx)
            .await
            .unwrap();
        let explain = sqlx::AssertSqlSafe(format!("EXPLAIN {}", revision_users::ASSIGNED_SQL));
        let rows: Vec<String> = sqlx::query_scalar(explain)
            .bind(vec!["k-1".to_string()])
            .fetch_all(&mut *tx)
            .await
            .unwrap();
        tx.rollback().await.unwrap();
        rows.join("\n")
    };

    // Assert: both read `revisions_changeset_unset`, not the changeset index
    // of every revision.
    assert!(probe.contains("revisions_changeset_unset"), "{probe}");
    assert!(update.contains("revisions_changeset_unset"), "{update}");
    // And the assignment lookup reads the partial index on the account
    // database's audit log.
    assert!(
        assigned.contains("audit_entries_key_assigned"),
        "{assigned}"
    );
}

fn hours_ago(hours: i64) -> DateTime<Utc> {
    Utc::now() - TimeDelta::hours(hours)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_userless_keys_old_revisions_stay_null_after_it_is_assigned() {
    // Arrange: a userless key publishes 5 hours ago and again 1 hour ago;
    // it is given to alice 3 hours ago.
    let db = test_db().await;
    let app = app(&db).await;
    let (other, catalog) = second_store(&db, &app).await;
    let alice = user_id(&db.pool, TEST_USER).await;
    // An older audit entry, so the log's oldest entry is not the assignment.
    users::create(
        &db.pool,
        &NewUser {
            name: "carol",
            display_name: &DisplayName::default(),
        },
        &AuditActor::cli(),
        hours_ago(10),
    )
    .await
    .unwrap();
    keys::insert_legacy_test_key(&db.pool, "k-legacy", keys::Access::Write, "l", Utc::now()).await;
    revisions(&other, catalog, Some("k-legacy"), &["rev-before"], None).await;
    made_at(&other, "rev-before", hours_ago(5)).await;
    assign(&db.pool, "k-legacy", TEST_USER, hours_ago(3)).await;
    revisions(&other, catalog, Some("k-legacy"), &["rev-after"], None).await;
    made_at(&other, "rev-after", hours_ago(1)).await;

    // Act
    backfill(&other, app.accounts(), revision_users::BATCH, LIMITS)
        .await
        .unwrap();

    // Assert: only the revision made once the key was alice's is credited.
    assert_eq!(
        people(&other, catalog).await,
        [
            ("rev-after".to_string(), some(&alice)),
            ("rev-before".to_string(), None),
        ]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_key_moved_between_users_does_not_credit_the_first_users_revisions_to_the_second() {
    // Arrange: key `k-moved` is alice's from 6 hours ago and bob's from 3
    // hours ago; it publishes 4 hours ago (alice's time) and 1 hour ago
    // (bob's).
    let db = test_db().await;
    let app = app(&db).await;
    let (other, catalog) = second_store(&db, &app).await;
    users::create(
        &db.pool,
        &NewUser {
            name: "bob",
            display_name: &DisplayName::default(),
        },
        &AuditActor::cli(),
        hours_ago(10),
    )
    .await
    .unwrap();
    let bob = user_id(&db.pool, "bob").await;
    keys::insert_legacy_test_key(&db.pool, "k-moved", keys::Access::Write, "m", Utc::now()).await;
    assign(&db.pool, "k-moved", TEST_USER, hours_ago(6)).await;
    assign(&db.pool, "k-moved", "bob", hours_ago(3)).await;
    revisions(&other, catalog, Some("k-moved"), &["rev-alice-era"], None).await;
    made_at(&other, "rev-alice-era", hours_ago(4)).await;
    revisions(&other, catalog, Some("k-moved"), &["rev-bob-era"], None).await;
    made_at(&other, "rev-bob-era", hours_ago(1)).await;

    // Act
    backfill(&other, app.accounts(), revision_users::BATCH, LIMITS)
        .await
        .unwrap();

    // Assert: alice's era revision is not given to bob.
    assert_eq!(
        people(&other, catalog).await,
        [
            ("rev-alice-era".to_string(), None),
            ("rev-bob-era".to_string(), some(&bob)),
        ]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_key_with_no_assignment_entry_credits_from_the_oldest_audit_entry_on() {
    // Arrange: a key that was alice's from the start has no assignment
    // entry; one revision predates the whole audit log, one follows it.
    let db = test_db().await;
    let app = app(&db).await;
    let (other, catalog) = second_store(&db, &app).await;
    let alice = user_id(&db.pool, TEST_USER).await;
    key_of(&db.pool, "k-old", &alice).await;
    let oldest: DateTime<Utc> = sqlx::query_scalar("SELECT min(at) FROM audit_entries")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    revisions(&other, catalog, Some("k-old"), &["rev-pruned-era"], None).await;
    made_at(&other, "rev-pruned-era", oldest - TimeDelta::days(1)).await;
    revisions(&other, catalog, Some("k-old"), &["rev-kept-era"], None).await;
    made_at(&other, "rev-kept-era", oldest + TimeDelta::hours(1)).await;

    // Act
    backfill(&other, app.accounts(), revision_users::BATCH, LIMITS)
        .await
        .unwrap();

    // Assert: what predates the oldest audit entry cannot be attributed.
    assert_eq!(
        people(&other, catalog).await,
        [
            ("rev-kept-era".to_string(), some(&alice)),
            ("rev-pruned-era".to_string(), None),
        ]
    );
}
