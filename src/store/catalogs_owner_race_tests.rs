//! Issue #421: a change that audits a catalog resolves the catalog's owner
//! before it locks the catalog. An ownership transfer committing between the
//! two leaves the change holding a stale owner: the audit entry then resolves
//! the new owner's user row after the catalog lock, against the order every
//! writer keeps (users first, then catalogs). These tests force that
//! interleaving with held locks and watch `pg_locks`; no sleep decides it.

use std::time::Duration;

use chrono::{DateTime, TimeZone, Utc};
use sqlx::{PgPool, Postgres, Transaction};

use super::*;
use crate::db::{test_db, TEST_TEAM};
use crate::labels::DisplayName;
use crate::store::audit::AuditActor;
use crate::test_locks::{expect_row_lock_waiter, wait_waiter};

/// How long the test waits for a spawned change or a lock under test.
const LIMIT: Duration = Duration::from_secs(30);

fn now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 11, 29, 12, 0, 0).unwrap()
}

/// The ids the race needs.
struct Fixture {
    /// The user the catalog is transferred to.
    new_person: String,
    /// That user's personal team.
    new_team: String,
}

/// Creates catalog `pg` owned by [`TEST_TEAM`] (a personal team) and user
/// `alice`, whose personal team is the transfer's destination.
async fn fixture(pool: &PgPool) -> Fixture {
    let alice = crate::store::users::NewUser {
        name: "alice",
        display_name: &DisplayName::default(),
    };
    crate::store::users::create(pool, &alice, &AuditActor::cli(), now())
        .await
        .unwrap();
    create(
        pool,
        &NewCatalog {
            name: "pg",
            display_name: &DisplayName::default(),
            description: "",
            owner_team: TEST_TEAM,
        },
        &AuditActor::cli(),
        now(),
    )
    .await
    .unwrap();
    let new_person = sqlx::query_scalar("SELECT id FROM users WHERE name = 'alice'")
        .fetch_one(pool)
        .await
        .unwrap();
    let new_team = sqlx::query_scalar("SELECT id FROM teams WHERE name = 'alice'")
        .fetch_one(pool)
        .await
        .unwrap();
    Fixture {
        new_person,
        new_team,
    }
}

/// The backend pid a transaction runs on.
async fn pid_of(tx: &mut Transaction<'_, Postgres>) -> i32 {
    sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut **tx)
        .await
        .unwrap()
}

/// Runs `change` (a write that audits catalog `pg`) while an ownership
/// transfer to `alice` is uncommitted and `alice`'s user row is held
/// `FOR UPDATE` (as `users::delete` holds it), and commits the transfer
/// once the change has read the old owner and queued for the catalog.
///
/// Then asks for the catalog's lock as the deletion would, under a timeout:
/// if the change took `alice`'s row after the catalog lock, the two wait
/// for each other and Postgres aborts one of them.
async fn race<F, Fut>(change: F)
where
    F: FnOnce(PgPool) -> Fut,
    Fut: std::future::Future<Output = Result<(), OkfError>> + Send + 'static,
{
    race_holding(
        TransferLock::NoKeyUpdate,
        |_| std::future::ready(()),
        |pool, ()| change(pool),
    )
    .await;
}

/// How the uncommitted transfer holds the catalog row.
#[derive(Clone, Copy)]
enum TransferLock {
    /// What a bare `UPDATE` of `owner_team_id` takes: it queues writers that
    /// lock the catalog `FOR UPDATE`/`FOR NO KEY UPDATE`, not one that only
    /// needs it to stay (`FOR KEY SHARE`, a grant's foreign key).
    NoKeyUpdate,
    /// `FOR UPDATE`: queues the writers that only hold the catalog
    /// `FOR KEY SHARE` too (issue #1273), as a transfer racing a deletion
    /// of the catalog would.
    Update,
}

/// [`race`] for a change that is given what `prepare` set up (a sign-in
/// code to redeem) before the transfer starts, and that the transfer holds
/// the catalog as `lock` says.
async fn race_holding<S, P, PFut, F, Fut>(lock: TransferLock, prepare: P, change: F)
where
    P: FnOnce(PgPool) -> PFut,
    PFut: std::future::Future<Output = S>,
    F: FnOnce(PgPool, S) -> Fut,
    Fut: std::future::Future<Output = Result<(), OkfError>> + Send + 'static,
{
    let db = test_db().await;
    let fixture = fixture(&db.pool).await;
    let prepared = prepare(db.pool.clone()).await;
    // The transfer: owner changed, not yet committed.
    let mut transfer = db.pool.begin().await.unwrap();
    let transfer_pid = pid_of(&mut transfer).await;
    if matches!(lock, TransferLock::Update) {
        sqlx::query("SELECT 1 FROM catalogs WHERE name = 'pg' FOR UPDATE")
            .execute(&mut *transfer)
            .await
            .unwrap();
    }
    sqlx::query("UPDATE catalogs SET owner_team_id = $1 WHERE name = 'pg'")
        .bind(&fixture.new_team)
        .execute(&mut *transfer)
        .await
        .unwrap();
    // The new owner's deletion has its user row.
    let mut deletion = db.pool.begin().await.unwrap();
    let deletion_pid = pid_of(&mut deletion).await;
    sqlx::query("SELECT 1 FROM users WHERE id = $1 FOR UPDATE")
        .bind(&fixture.new_person)
        .execute(&mut *deletion)
        .await
        .unwrap();

    let writer = tokio::spawn(change(db.pool.clone(), prepared));
    // The writer has read the old owner and waits for the catalog row.
    expect_row_lock_waiter(&db.pool, transfer_pid, "catalogs").await;
    transfer.commit().await.unwrap();
    // The writer now waits for the new owner's user row.
    let mut probe = db.pool.acquire().await.unwrap();
    wait_waiter(&mut probe, deletion_pid).await;

    // The deletion asks for the catalog: free unless the writer holds it.
    let asked = tokio::time::timeout(LIMIT, async {
        sqlx::query("SET LOCAL lock_timeout = '20s'")
            .execute(&mut *deletion)
            .await?;
        sqlx::query("SELECT 1 FROM catalogs WHERE name = 'pg' FOR UPDATE")
            .execute(&mut *deletion)
            .await
    })
    .await
    .expect("the deletion's catalog lock was never granted nor refused");
    deletion.rollback().await.unwrap();
    let written = tokio::time::timeout(LIMIT, writer)
        .await
        .expect("the writer never finished")
        .expect("the writer did not panic");

    assert!(
        asked.is_ok(),
        "the deletion was aborted by a lock cycle with the writer: {asked:?}"
    );
    assert!(
        written.is_ok(),
        "the writer was aborted by a lock cycle with the deletion: {written:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_details_change_racing_an_ownership_transfer_never_takes_the_new_owner_late() {
    race(|pool| async move {
        let change = DetailsChange {
            catalog: "pg",
            display_name: None,
            description: Some("changed"),
            owner: None,
        };
        update_details(&pool, &change, &AuditActor::cli(), now())
            .await
            .map(|_| ())
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_maintenance_change_racing_an_ownership_transfer_never_takes_the_new_owner_late() {
    race(|pool| async move {
        let change = MaintenanceChange {
            catalog: "pg",
            to: Switch::Off,
            owner: None,
        };
        set_maintenance(&pool, &change, &AuditActor::cli(), now())
            .await
            .map(|_| ())
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_second_transfer_racing_the_first_never_takes_the_old_owner_late() {
    // The writer moves the catalog to the fixture team: the owner it
    // replaces is the one the first transfer made, not the one it read.
    race(|pool| async move {
        set_owner(&pool, "pg", TEST_TEAM, &AuditActor::cli(), now())
            .await
            .map(|_| ())
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_deletion_racing_an_ownership_transfer_never_takes_the_new_owner_late() {
    race(|pool| async move { delete(&pool, "pg", false, &AuditActor::cli(), now()).await }).await;
}

/// A key, a sign-in code and a redeemed grant name the catalog through a
/// foreign key, which holds it `FOR KEY SHARE` while their entry resolves
/// the catalog's owner (`audit::key_teams`, `audit::code_teams`, issue
/// #1273). A writer queued behind a transfer that holds the catalog
/// `FOR UPDATE` reads the owner it had when its people were locked.
#[tokio::test(flavor = "multi_thread")]
async fn a_key_created_racing_an_ownership_transfer_never_takes_the_new_owner_late() {
    race_holding(
        TransferLock::Update,
        |_| std::future::ready(()),
        |pool, ()| async move {
            let names = ["pg".to_string()];
            let new = crate::store::keys::NewKey {
                name: "racer",
                access: crate::store::keys::Access::Read,
                maintenance_report: false,
                grants: crate::store::keys::Grants::Catalogs(&names),
                default_catalog: None,
                actor: "example-actor",
                user: crate::db::TEST_USER,
                self_issued: false,
                expires_at: None,
                levels: &[],
            };
            crate::store::keys::create_with_id(&pool, &new, &AuditActor::cli(), now())
                .await
                .map(|_| ())
        },
    )
    .await;
}

fn new_code<'a>(names: &'a [String]) -> crate::store::oauth::codes::NewSignInCode<'a> {
    crate::store::oauth::codes::NewSignInCode {
        name: "racer",
        access: crate::store::keys::Access::Read,
        grants: crate::store::keys::Grants::Catalogs(names),
        default_catalog: None,
        actor: "example-actor",
        expires_at: now() + chrono::TimeDelta::hours(24),
        user: crate::db::TEST_USER,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_sign_in_code_created_racing_an_ownership_transfer_never_takes_the_new_owner_late() {
    race_holding(
        TransferLock::Update,
        |_| std::future::ready(()),
        |pool, ()| async move {
            let names = ["pg".to_string()];
            crate::store::oauth::codes::create(&pool, &new_code(&names), &AuditActor::cli(), now())
                .await
                .map(|_| ())
        },
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_sign_in_code_redeemed_racing_an_ownership_transfer_never_takes_the_new_owner_late() {
    race_holding(
        TransferLock::Update,
        |pool| async move {
            let names = ["pg".to_string()];
            let code = crate::store::oauth::codes::create(
                &pool,
                &new_code(&names),
                &AuditActor::cli(),
                now(),
            )
            .await
            .unwrap();
            let client = crate::store::oauth::codes::insert_test_client(
                &pool,
                "dcr-client",
                crate::store::oauth::clients::ClientKind::Dcr,
                "https://client.example.com/callback",
            )
            .await;
            (code.id, client)
        },
        |pool, (code_id, client)| async move {
            crate::store::oauth::codes::redeem(&pool, &code_id, &client, now())
                .await
                .map(|_| ())
        },
    )
    .await;
}

fn owner_moved() -> OkfError {
    OkfError::Busy {
        reason: audit::OWNER_MOVED.to_string(),
    }
}

#[tokio::test]
async fn a_moved_owner_restarts_the_change_a_bounded_number_of_times() {
    let mut runs = 0;

    let result: Result<(), OkfError> = audit::restart_on_owner_move(|| {
        runs += 1;
        std::future::ready(Err(owner_moved()))
    })
    .await;

    assert!(matches!(result, Err(OkfError::Busy { .. })), "{result:?}");
    assert_eq!(runs, 3, "three attempts, then the retryable busy");
}

#[tokio::test]
async fn a_restart_stops_at_the_first_attempt_that_does_not_find_the_owner_moved() {
    let mut runs = 0;

    let result = audit::restart_on_owner_move(|| {
        runs += 1;
        let answer = if runs == 1 {
            Err(owner_moved())
        } else {
            Ok(runs)
        };
        std::future::ready(answer)
    })
    .await;

    assert_eq!(result.unwrap(), 2);
    let mut other = 0;
    let refused: Result<(), OkfError> = audit::restart_on_owner_move(|| {
        other += 1;
        std::future::ready(Err(OkfError::Busy {
            reason: "a deadlock".to_string(),
        }))
    })
    .await;
    assert!(refused.is_err());
    assert_eq!(other, 1, "another busy is not restarted here");
}
