//! `ended_page` (issue #1618): the coordination prune's account-side read of
//! the credentials that were revoked or expired within its window, a keyset
//! page at a time, on the partial indexes of accounts migrations 0061 and
//! 0062. Each test has an isolated database.
use super::*;
use crate::db::test_db;
use chrono::TimeDelta;

/// The pass's time. Fixed, so the ages below are exact.
fn now() -> DateTime<Utc> {
    "2026-12-12T12:00:00Z".parse().expect("a time")
}

/// The window's start: a 30-day `identity_idle_expiry` before [`now`].
fn since() -> DateTime<Utc> {
    now() - TimeDelta::days(30)
}

/// Inserts `count` keys named `<prefix><n>` whose `column` (`revoked_at`,
/// `expires_at` or neither) is `at` plus `n` seconds.
async fn keys(pool: &PgPool, prefix: &str, count: i32, column: Option<&str>, at: DateTime<Utc>) {
    let (revoked, expires) = match column {
        Some("revoked_at") => ("$3 + n * interval '1 second'", "NULL"),
        Some("expires_at") => ("NULL", "$3 + n * interval '1 second'"),
        _ => ("NULL", "NULL"),
    };
    // `AssertSqlSafe`: the two expressions are this test's own constants.
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "INSERT INTO api_keys (id, name, sha256, access, all_catalogs, actor, created_at, \
                               revoked_at, expires_at) \
         SELECT $1 || n, $1 || n, decode(md5($1 || n) || md5('k' || n), 'hex'), 'read', true, \
                'a', $3, {revoked}, {expires} \
         FROM generate_series(1, $2) AS n"
    )))
    .bind(prefix)
    .bind(count)
    .bind(at)
    .execute(pool)
    .await
    .unwrap();
}

/// Every id `ended_page` returns for `kind`, read `limit` at a time from the
/// window's start, and how many pages that took.
async fn read_all(pool: &PgPool, kind: Ended, limit: i64) -> (Vec<String>, usize) {
    let mut cursor = (since(), String::new());
    let mut ids = Vec::new();
    let mut pages = 0;
    loop {
        let page = ended_page(pool, kind, (cursor.0, &cursor.1), now(), limit)
            .await
            .unwrap();
        pages += 1;
        let short = i64::try_from(page.len()).is_ok_and(|n| n < limit);
        ids.extend(page.iter().map(|(_, id)| id.clone()));
        match page.into_iter().last() {
            Some(last) if !short => cursor = last,
            _ => break,
        }
    }
    ids.sort();
    (ids, pages)
}

#[tokio::test(flavor = "multi_thread")]
async fn ended_pages_return_each_credential_that_ended_in_the_window_once() {
    // Arrange: inside the window 5 revoked and 5 expired; outside it keys
    // revoked or expired before it, keys that expire later and live keys.
    let db = test_db().await;
    keys(
        &db.pool,
        "rev-",
        5,
        Some("revoked_at"),
        now() - TimeDelta::days(1),
    )
    .await;
    keys(
        &db.pool,
        "exp-",
        5,
        Some("expires_at"),
        now() - TimeDelta::days(1),
    )
    .await;
    keys(
        &db.pool,
        "old-rev-",
        3,
        Some("revoked_at"),
        since() - TimeDelta::days(1),
    )
    .await;
    keys(
        &db.pool,
        "old-exp-",
        3,
        Some("expires_at"),
        since() - TimeDelta::days(1),
    )
    .await;
    keys(
        &db.pool,
        "later-",
        3,
        Some("expires_at"),
        now() + TimeDelta::hours(1),
    )
    .await;
    keys(&db.pool, "live-", 3, None, now()).await;

    // Act: pages of two, so the keyset cursor carries over page ends.
    let (revoked, revoked_pages) = read_all(&db.pool, Ended::Revoked, 2).await;
    let (expired, expired_pages) = read_all(&db.pool, Ended::Expired, 2).await;

    // Assert
    let named = |prefix: &str| -> Vec<String> { (1..=5).map(|n| format!("{prefix}{n}")).collect() };
    assert_eq!(revoked, named("rev-"));
    assert_eq!(expired, named("exp-"));
    assert_eq!((revoked_pages, expired_pages), (3, 3));
}

/// `EXPLAIN (ANALYZE)` of `sql` with the prune's first-page binds.
async fn plan_of(pool: &PgPool, sql: &str) -> String {
    // `AssertSqlSafe`: the text is one of this crate's constants.
    sqlx::query_scalar::<_, String>(sqlx::AssertSqlSafe(format!(
        "EXPLAIN (ANALYZE, BUFFERS, COSTS OFF, TIMING OFF) {sql}"
    )))
    .bind(since())
    .bind("")
    .bind(now())
    .bind(1000_i64)
    .fetch_all(pool)
    .await
    .unwrap()
    .join("\n")
}

/// Brooke's review of PR #1621: with a long credential history (live keys,
/// and keys that ended long before the window), each page reads its partial
/// index from the cursor, not the table.
#[tokio::test(flavor = "multi_thread")]
async fn ended_pages_read_their_partial_indexes_not_the_credential_history() {
    // Arrange: 60,000 live keys, 20,000 revoked and 20,000 expired before the
    // window, and a few that ended inside it.
    let db = test_db().await;
    keys(&db.pool, "live-", 60_000, None, now()).await;
    keys(
        &db.pool,
        "old-rev-",
        20_000,
        Some("revoked_at"),
        since() - TimeDelta::days(60),
    )
    .await;
    keys(
        &db.pool,
        "old-exp-",
        20_000,
        Some("expires_at"),
        since() - TimeDelta::days(60),
    )
    .await;
    keys(
        &db.pool,
        "rev-",
        5,
        Some("revoked_at"),
        now() - TimeDelta::days(1),
    )
    .await;
    keys(
        &db.pool,
        "exp-",
        5,
        Some("expires_at"),
        now() - TimeDelta::days(1),
    )
    .await;
    sqlx::query("ANALYZE api_keys")
        .execute(&db.pool)
        .await
        .unwrap();

    // Act
    let revoked = plan_of(&db.pool, ENDED_REVOKED_SQL).await;
    let expired = plan_of(&db.pool, ENDED_EXPIRED_SQL).await;

    // Assert
    for (plan, index) in [
        (&revoked, "api_keys_revoked"),
        (&expired, "api_keys_expires"),
    ] {
        assert!(plan.contains(index), "{index} not used:\n{plan}");
        assert!(!plan.contains("Seq Scan on api_keys"), "{plan}");
        assert!(!plan.contains("Rows Removed by Filter"), "{plan}");
        assert!(!plan.contains("Sort"), "{plan}");
    }
}
