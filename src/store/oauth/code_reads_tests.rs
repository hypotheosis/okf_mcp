//! The filtered and by-id sign-in code reads (issue #1080).
use super::*;
use crate::db::pg_support::TestDb;
use crate::db::{test_db, TEST_TEAM, TEST_USER};
use crate::store::catalogs;
use crate::store::users::tests::seed_user;

/// A database holding catalogs `main` and `other`.
async fn with_catalogs() -> TestDb {
    let db = test_db().await;
    for name in ["main", "other"] {
        catalogs::create(
            &db.pool,
            &catalogs::NewCatalog {
                name,
                display_name: &crate::labels::DisplayName::default(),
                description: "",
                owner_team: TEST_TEAM,
            },
            &AuditActor::cli(),
            Utc::now(),
        )
        .await
        .unwrap();
    }
    db
}

/// Mints a code named `name` for `user` with `grants`.
async fn mint(pool: &PgPool, name: &str, user: &str, grants: Grants<'_>) -> String {
    let new = NewSignInCode {
        name,
        access: Access::Read,
        grants,
        default_catalog: None,
        actor: "example-actor",
        expires_at: Utc::now() + TimeDelta::hours(1),
        user,
    };
    create(pool, &new, &AuditActor::cli(), Utc::now())
        .await
        .unwrap()
        .id
}

/// `manages_grants`' rule for a caller reaching exactly `names`.
fn inside(record: &SignInCodeRecord, names: &[String]) -> bool {
    !record.all_catalogs && record.catalogs.iter().all(|name| names.contains(name))
}

#[tokio::test(flavor = "multi_thread")]
async fn a_filtered_read_answers_what_listing_every_code_and_filtering_did() {
    // Arrange: codes of two users over every shape of grant, one with no user.
    let db = with_catalogs().await;
    seed_user(&db.pool, "alice", None).await;
    let main = ["main".to_string()];
    let other = ["other".to_string()];
    let both = ["main".to_string(), "other".to_string()];
    mint(&db.pool, "a-main", "alice", Grants::Catalogs(&main)).await;
    mint(&db.pool, "a-other", "alice", Grants::Catalogs(&other)).await;
    mint(&db.pool, "a-all", "alice", Grants::All).await;
    mint(&db.pool, "t-both", TEST_USER, Grants::Catalogs(&both)).await;
    mint(&db.pool, "t-main", TEST_USER, Grants::Catalogs(&main)).await;
    let orphan = mint(&db.pool, "orphan", TEST_USER, Grants::Catalogs(&main)).await;
    sqlx::query("UPDATE sign_in_codes SET user_id = NULL WHERE id = $1")
        .bind(&orphan)
        .execute(&db.pool)
        .await
        .unwrap();
    let all = list(&db.pool).await.unwrap();
    assert_eq!(all.len(), 6);
    let reached = ["main".to_string()];

    // Act and assert: every combination equals the in-memory filter.
    for user_name in [None, Some("alice"), Some(TEST_USER), Some("nobody")] {
        for reaching in [None, Some(&reached[..]), Some(&[][..])] {
            let filtered = list_filtered(
                &db.pool,
                &CodeFilter {
                    user_name,
                    reaching,
                },
            )
            .await
            .unwrap();
            let expected: Vec<_> = all
                .iter()
                .filter(|record| user_name.is_none_or(|name| record.user.as_deref() == Some(name)))
                .filter(|record| reaching.is_none_or(|names| inside(record, names)))
                .cloned()
                .collect();
            assert_eq!(filtered, expected, "{user_name:?} reaching {reaching:?}");
        }
    }
    let alice_main = list_filtered(
        &db.pool,
        &CodeFilter {
            user_name: Some("alice"),
            reaching: Some(&reached),
        },
    )
    .await
    .unwrap();
    assert_eq!(
        alice_main
            .iter()
            .map(|c| c.name.as_str())
            .collect::<Vec<_>>(),
        ["a-main"]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_code_by_id_is_found_unknown_ids_and_nul_ids_are_none() {
    let db = with_catalogs().await;
    let main = ["main".to_string()];
    let id = mint(&db.pool, "by-id", TEST_USER, Grants::Catalogs(&main)).await;
    mint(&db.pool, "neighbour", TEST_USER, Grants::All).await;

    let found = record_by_id(&db.pool, &id).await.unwrap().expect("found");
    let unknown = record_by_id(&db.pool, "no-such-id").await.unwrap();
    // Postgres refuses NUL in text; the read must not reach it.
    let nul = record_by_id(&db.pool, "a\0b").await.unwrap();

    let listed = list(&db.pool).await.unwrap();
    assert_eq!(Some(&found), listed.iter().find(|code| code.id == id));
    assert_eq!(found.catalogs, ["main"]);
    assert!(unknown.is_none());
    assert!(nul.is_none());
}

/// The plan of `sql` with the given binds, sequential scans left on.
async fn plan_of(pool: &PgPool, sql: &'static str, user: Option<&str>) -> String {
    // `AssertSqlSafe`: the text is a constant of this module.
    let explain = sqlx::AssertSqlSafe(format!("EXPLAIN {sql}"));
    let query = sqlx::query_scalar::<_, String>(explain).bind(user);
    let rows = if sql == BY_ID_SQL {
        query.fetch_all(pool).await
    } else {
        query.bind(None::<Vec<String>>).fetch_all(pool).await
    };
    rows.unwrap().join("\n")
}

/// Issue #1080: with many codes of other users, one user's codes and one
/// code by id are read through an index, not by scanning every code.
#[tokio::test(flavor = "multi_thread")]
async fn the_per_user_and_by_id_reads_use_an_index_not_a_scan_of_every_code() {
    // Arrange: 20,000 codes of one user, 3 of another.
    let db = with_catalogs().await;
    let alice = seed_user(&db.pool, "alice", None).await;
    seed_user(&db.pool, "bob", None).await;
    sqlx::query(
        "INSERT INTO sign_in_codes (name, sha256, access, all_catalogs, actor, created_at, \
                                    expires_at, user_id) \
         SELECT 'bulk', decode(md5(n::text) || md5(n::text), 'hex'), 'read', true, 'a', now(), \
                now() + interval '1 hour', (SELECT id FROM users WHERE name = 'bob') \
         FROM generate_series(1, 20000) AS n",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    let main = ["main".to_string()];
    for name in ["one", "two", "three"] {
        mint(&db.pool, name, "alice", Grants::Catalogs(&main)).await;
    }
    sqlx::query("ANALYZE sign_in_codes")
        .execute(&db.pool)
        .await
        .unwrap();
    let _ = alice;

    // Act
    let by_user = plan_of(&db.pool, FILTERED_BY_USER_SQL, Some("alice")).await;
    let by_id = plan_of(&db.pool, BY_ID_SQL, Some("some-id")).await;
    let found = list_filtered(
        &db.pool,
        &CodeFilter {
            user_name: Some("alice"),
            reaching: None,
        },
    )
    .await
    .unwrap();

    // Assert
    assert_eq!(found.len(), 3);
    assert!(by_user.contains("sign_in_codes_user_id"), "{by_user}");
    assert!(!by_user.contains("Seq Scan on sign_in_codes"), "{by_user}");
    assert!(by_id.contains("sign_in_codes_pkey"), "{by_id}");
    assert!(!by_id.contains("Seq Scan on sign_in_codes"), "{by_id}");
}
