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
                    page: None,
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
            page: None,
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

/// Tells the planner the table has 100,000 distinct users, as it has at the
/// scale these plans are for (issue #1249): with the test's two users it
/// would assume each owns half the codes, and then a walk of
/// `sign_in_codes_page` filtered by user looks as cheap as the user's own
/// index. Run before `ANALYZE`.
async fn assume_many_users(pool: &PgPool) {
    sqlx::query("ALTER TABLE sign_in_codes ALTER COLUMN user_id SET (n_distinct = 100000)")
        .execute(pool)
        .await
        .unwrap();
}

/// The plan of `sql` with the given binds, sequential scans left on. A
/// filtered read binds the user, the reach, a position and a limit.
async fn plan_of(
    pool: &PgPool,
    sql: &'static str,
    user: Option<&str>,
    position: (DateTime<Utc>, &str),
) -> String {
    // `AssertSqlSafe`: the text is a constant of this module.
    let explain = sqlx::AssertSqlSafe(format!(
        "EXPLAIN (ANALYZE, BUFFERS, COSTS OFF, TIMING OFF) {sql}"
    ));
    let query = sqlx::query_scalar::<_, String>(explain).bind(user);
    let rows = if sql == BY_ID_SQL {
        query.fetch_all(pool).await
    } else {
        query
            .bind(None::<Vec<String>>)
            .bind(position.0)
            .bind(position.1)
            .bind(Some(101_i64))
            .fetch_all(pool)
            .await
    };
    rows.unwrap().join("\n")
}

/// [`plan_of`] for `FILTERED_BY_USER_SQL` as a generic plan, the one a pooled
/// connection's cached statement uses after its fifth run: prepared, with
/// `plan_cache_mode` forced, then explained through `EXECUTE`.
async fn generic_plan_of(pool: &PgPool, user: &str, position: (DateTime<Utc>, &str)) -> String {
    let mut conn = pool.acquire().await.expect("a connection");
    sqlx::query("SET plan_cache_mode = force_generic_plan")
        .execute(&mut *conn)
        .await
        .unwrap();
    let prepare = sqlx::AssertSqlSafe(format!(
        "PREPARE page (text, text[], timestamptz, text, bigint) AS {FILTERED_BY_USER_SQL}"
    ));
    sqlx::query(prepare).execute(&mut *conn).await.unwrap();
    // The user is this test's own constant, so it is written into the text.
    let explain = sqlx::AssertSqlSafe(format!(
        "EXPLAIN (ANALYZE, BUFFERS, COSTS OFF, TIMING OFF) EXECUTE page \
         ('{user}', NULL, '{}', '{}', 101)",
        position.0.to_rfc3339(),
        position.1
    ));
    let rows = sqlx::query_scalar::<_, String>(explain)
        .fetch_all(&mut *conn)
        .await
        .unwrap();
    // The connection goes back to the pool as it came.
    sqlx::query("DEALLOCATE page")
        .execute(&mut *conn)
        .await
        .unwrap();
    sqlx::query("RESET plan_cache_mode")
        .execute(&mut *conn)
        .await
        .unwrap();
    rows.join("\n")
}

/// Issue #1080: with many codes of other users, one user's codes and one
/// code by id are read through an index, not by scanning every code. Issue
/// #1081: and a page of them reads its rows from the index in the listing's
/// order, in no more rows than the page, not all of the user's.
#[tokio::test(flavor = "multi_thread")]
async fn the_per_user_and_by_id_reads_use_an_index_not_a_scan_of_every_code() {
    // Arrange: 100,000 codes of one user (a table where reading a page of the
    // codes by their ids beats scanning it), 3 of another.
    let db = with_catalogs().await;
    seed_user(&db.pool, "alice", None).await;
    seed_user(&db.pool, "bob", None).await;
    bulk(&db.pool, "bob", 100_000).await;
    let main = ["main".to_string()];
    for name in ["one", "two", "three"] {
        mint(&db.pool, name, "alice", Grants::Catalogs(&main)).await;
    }
    assume_many_users(&db.pool).await;
    sqlx::query("ANALYZE sign_in_codes")
        .execute(&db.pool)
        .await
        .unwrap();

    // Act
    let first = (DateTime::from_timestamp(END_OF_TIME, 0).unwrap(), "");
    let by_user = plan_of(&db.pool, FILTERED_BY_USER_SQL, Some("alice"), first).await;
    let by_bob = plan_of(&db.pool, FILTERED_BY_USER_SQL, Some("bob"), first).await;
    let by_id = plan_of(&db.pool, BY_ID_SQL, Some("some-id"), first).await;
    let generic = generic_plan_of(&db.pool, "bob", first).await;
    let found = list_filtered(
        &db.pool,
        &CodeFilter {
            user_name: Some("alice"),
            reaching: None,
            page: None,
        },
    )
    .await
    .unwrap();

    // Assert
    assert_eq!(found.len(), 3);
    assert!(by_user.contains("sign_in_codes_user_page"), "{by_user}");
    assert!(!by_user.contains("Seq Scan on sign_in_codes"), "{by_user}");
    // A page of the 100,000 reads 101 index rows and stops.
    assert!(by_bob.contains("sign_in_codes_user_page"), "{by_bob}");
    assert!(!by_bob.contains("Seq Scan on sign_in_codes"), "{by_bob}");
    let most = by_bob
        .lines()
        .filter(|line| line.contains("using sign_in_codes_user_page"))
        .map(rows_scanned)
        .max()
        .expect("the index scans");
    assert_eq!(most, 101, "{by_bob}");
    // The generic plan, made before any value is known, does the same.
    assert!(
        generic.contains("using sign_in_codes_user_page"),
        "{generic}"
    );
    assert!(!generic.contains("Seq Scan on sign_in_codes"), "{generic}");
    let most = generic
        .lines()
        .filter(|line| line.contains("using sign_in_codes_user_page"))
        .map(rows_scanned)
        .max()
        .expect("the index scans");
    assert_eq!(most, 101, "{generic}");
    assert!(by_id.contains("sign_in_codes_pkey"), "{by_id}");
    assert!(!by_id.contains("Seq Scan on sign_in_codes"), "{by_id}");
}

/// Inserts `count` codes of `user` straight into the table, all made at the
/// one instant 2026-01-01 00:00:00 UTC.
async fn bulk_tied(pool: &PgPool, user: &str, count: i32) {
    sqlx::query(
        "INSERT INTO sign_in_codes (name, sha256, access, all_catalogs, actor, created_at, \
                                    expires_at, user_id) \
         SELECT 'tied', decode(md5('tied' || $1 || n::text) || md5(n::text || $1 || 'tied'), 'hex'), 'read', true, \
                'a', timestamptz '2026-01-01 00:00:00+00', \
                now() + interval '1 hour', (SELECT id FROM users WHERE name = $1) \
         FROM generate_series(1, $2) AS n",
    )
    .bind(user)
    .bind(count)
    .execute(pool)
    .await
    .unwrap();
}

/// The buffers (hit and read) the whole of an `EXPLAIN (BUFFERS)` plan touched:
/// its first `Buffers:` line is the root node's.
fn buffers_of(plan: &str) -> u64 {
    let line = plan
        .lines()
        .find(|line| line.trim_start().starts_with("Buffers:"))
        .unwrap_or_else(|| panic!("no buffers in\n{plan}"));
    line.split_whitespace()
        .filter_map(|word| {
            word.strip_prefix("hit=")
                .or_else(|| word.strip_prefix("read="))
        })
        .map(|count| count.parse::<u64>().expect("a buffer count"))
        .sum()
}

/// #1081 review: a page deep inside a large group of codes made at one instant
/// seeks the index to its place, not scanning the group from its start and
/// filtering: no row is removed by a filter and the pages touched stay a
/// page's worth.
#[tokio::test(flavor = "multi_thread")]
async fn a_page_deep_inside_a_group_of_equal_creation_times_does_not_rescan_the_group() {
    // Arrange: 100,000 codes of one user made at one instant, the cursor at
    // the 50,000th by id, and a few older codes after the group.
    let db = with_catalogs().await;
    seed_user(&db.pool, "bob", None).await;
    bulk_tied(&db.pool, "bob", 100_000).await;
    bulk(&db.pool, "bob", 20).await;
    assume_many_users(&db.pool).await;
    sqlx::query("ANALYZE sign_in_codes")
        .execute(&db.pool)
        .await
        .unwrap();
    let deep: String = sqlx::query_scalar(
        "SELECT id FROM sign_in_codes WHERE name = 'tied' ORDER BY id OFFSET 50000 LIMIT 1",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    let tied_at: DateTime<Utc> = "2026-01-01T00:00:00Z".parse().unwrap();
    let position = (tied_at, deep.as_str());

    // Act
    let called = plan_of(&db.pool, FILTERED_BY_USER_SQL, Some("bob"), position).await;
    let generic = generic_plan_of(&db.pool, "bob", position).await;

    // Assert: the same for the values-known plan and the generic plan.
    for plan in [&called, &generic] {
        assert!(plan.contains("using sign_in_codes_user_page"), "{plan}");
        assert!(!plan.contains("Seq Scan on sign_in_codes"), "{plan}");
        assert!(!plan.contains("Rows Removed by Filter"), "{plan}");
        for scan in plan
            .lines()
            .filter(|line| line.contains("using sign_in_codes_user_page"))
        {
            assert!(
                rows_scanned(scan) <= 101,
                "an index scan read more than a page:\n{plan}"
            );
        }
        // About a page of index and table pages, not the tens of thousands of
        // the group before the cursor.
        assert!(buffers_of(plan) < 1_500, "{plan}");
    }
}

/// The rows an `EXPLAIN ANALYZE` node line reports (`rows=N `).
fn rows_scanned(line: &str) -> u64 {
    line.split("rows=")
        .nth(1)
        .and_then(|rest| rest.split(|c: char| !c.is_ascii_digit()).next())
        .and_then(|digits| digits.parse().ok())
        .expect("a rows count")
}

/// Inserts `count` codes of `user` straight into the table, one second apart.
async fn bulk(pool: &PgPool, user: &str, count: i32) {
    sqlx::query(
        "INSERT INTO sign_in_codes (name, sha256, access, all_catalogs, actor, created_at, \
                                    expires_at, user_id) \
         SELECT 'bulk', decode(md5($1 || n::text) || md5(n::text || $1), 'hex'), 'read', true, \
                'a', timestamptz '2026-01-01 00:00:00+00' + n * interval '1 second', \
                now() + interval '1 hour', (SELECT id FROM users WHERE name = $1) \
         FROM generate_series(1, $2) AS n",
    )
    .bind(user)
    .bind(count)
    .execute(pool)
    .await
    .unwrap();
}

/// Walks `filter` a page of `limit` at a time, as the routes do.
async fn walk(pool: &PgPool, filter: &CodeFilter<'_>, limit: i64) -> Vec<SignInCodeRecord> {
    let mut all = Vec::new();
    let mut after: Option<CodeCursor> = None;
    for _ in 0..1000 {
        let page = list_filtered(
            pool,
            &CodeFilter {
                page: Some(CodePage {
                    after: after.as_ref(),
                    limit,
                }),
                ..*filter
            },
        )
        .await
        .unwrap();
        let more = page.len() as i64 == limit;
        after = page.last().map(CodeCursor::of);
        all.extend(page);
        if !more {
            return all;
        }
    }
    panic!("a walk that does not end");
}

#[tokio::test(flavor = "multi_thread")]
async fn pages_walk_the_order_of_a_whole_read_with_no_gap_or_repeat_even_through_ties() {
    // Arrange: codes of one user, many of them at one instant.
    let db = with_catalogs().await;
    seed_user(&db.pool, "alice", None).await;
    seed_user(&db.pool, "bob", None).await;
    bulk(&db.pool, "alice", 30).await;
    bulk(&db.pool, "bob", 10).await;
    sqlx::query("UPDATE sign_in_codes SET created_at = timestamptz '2026-02-01 00:00:00+00' WHERE (extract(epoch FROM created_at))::bigint % 3 = 0")
        .execute(&db.pool)
        .await
        .unwrap();
    let filter = CodeFilter {
        user_name: Some("alice"),
        reaching: None,
        page: None,
    };
    let whole = list_filtered(&db.pool, &filter).await.unwrap();
    let everyone = list_filtered(&db.pool, &CodeFilter::default())
        .await
        .unwrap();

    // Act and assert: every page size gives the whole read.
    for limit in [1, 4, 30, 31, 100] {
        assert_eq!(walk(&db.pool, &filter, limit).await, whole, "limit {limit}");
        assert_eq!(
            walk(&db.pool, &CodeFilter::default(), limit).await,
            everyone,
            "limit {limit}"
        );
    }
    assert_eq!(whole.len(), 30);
    assert_eq!(everyone.len(), 40);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_page_keeps_the_reach_filter() {
    // Arrange: codes inside and beyond reach.
    let db = with_catalogs().await;
    seed_user(&db.pool, "alice", None).await;
    let main = ["main".to_string()];
    let both = ["main".to_string(), "other".to_string()];
    for index in 0..5 {
        mint(
            &db.pool,
            &format!("in-{index}"),
            "alice",
            Grants::Catalogs(&main),
        )
        .await;
        mint(
            &db.pool,
            &format!("out-{index}"),
            "alice",
            Grants::Catalogs(&both),
        )
        .await;
    }

    // Act
    let walked = walk(
        &db.pool,
        &CodeFilter {
            user_name: Some("alice"),
            reaching: Some(&main),
            page: None,
        },
        2,
    )
    .await;

    // Assert
    assert_eq!(walked.len(), 5);
    assert!(walked.iter().all(|code| code.name.starts_with("in-")));
}

#[test]
fn a_cursor_round_trips_and_only_one_this_server_gave_parses() {
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use base64::Engine;
    let cursor = CodeCursor(1_700_000_000_123_456, "id-1".to_string());
    let text = cursor.encode();
    assert_eq!(CodeCursor::parse(Some(&text)).unwrap(), Some(cursor));
    assert_eq!(CodeCursor::parse(None).unwrap(), None);
    assert_eq!(CodeCursor::parse(Some("")).unwrap(), None);
    let encode = |json: &str| URL_SAFE_NO_PAD.encode(json);
    for bad in [
        "not a cursor".to_string(),
        encode("[1]"),
        encode("[ 1, \"a\" ]"),
        encode("[1,\"a\\u0000\"]"),
        encode("[9223372036854775807,\"a\"]"),
        "A".repeat(5000),
    ] {
        let error = CodeCursor::parse(Some(&bad)).expect_err("a bad cursor");
        assert!(
            matches!(&error, OkfError::InvalidPath { path, .. } if path == "after"),
            "{error:?}"
        );
    }
}

/// Issue #1249: with many codes, a page of every user's codes (`GET
/// /oauth/codes`) reads a range of `sign_in_codes_page` in the listing's
/// order and stops at its limit, with no scan of the table, whether the
/// server plans it for the values or generically; and a page deep in the
/// list is a seek, not a walk from the start.
#[tokio::test(flavor = "multi_thread")]
async fn a_page_of_every_users_codes_reads_an_index_range_not_every_code() {
    // Arrange: 100,000 codes of one user and 3 of another, with a cursor
    // in the middle of the first user's.
    let db = with_catalogs().await;
    seed_user(&db.pool, "alice", None).await;
    seed_user(&db.pool, "bob", None).await;
    bulk(&db.pool, "bob", 100_000).await;
    let main = ["main".to_string()];
    for name in ["one", "two", "three"] {
        mint(&db.pool, name, "alice", Grants::Catalogs(&main)).await;
    }
    assume_many_users(&db.pool).await;
    sqlx::query("ANALYZE sign_in_codes")
        .execute(&db.pool)
        .await
        .unwrap();
    let deep: String = sqlx::query_scalar(
        "SELECT id FROM sign_in_codes WHERE name = 'bulk' \
         ORDER BY created_at DESC, id OFFSET 50000 LIMIT 1",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    let deep_at: DateTime<Utc> =
        sqlx::query_scalar("SELECT created_at FROM sign_in_codes WHERE id = $1")
            .bind(&deep)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    let first = (DateTime::from_timestamp(END_OF_TIME, 0).unwrap(), "");

    // Act
    let from_start = plan_of(&db.pool, FILTERED_SQL, None, first).await;
    let from_deep = plan_of(&db.pool, FILTERED_SQL, None, (deep_at, deep.as_str())).await;

    // Assert
    for plan in [&from_start, &from_deep] {
        assert!(plan.contains("using sign_in_codes_page"), "{plan}");
        assert!(!plan.contains("Seq Scan on sign_in_codes"), "{plan}");
        assert!(!plan.contains("Rows Removed by Filter"), "{plan}");
        let most = plan
            .lines()
            .filter(|line| line.contains("using sign_in_codes_page"))
            .map(rows_scanned)
            .max()
            .expect("the index scans");
        assert!(most <= 101, "an index scan read more than a page:\n{plan}");
        assert!(buffers_of(plan) < 1_500, "{plan}");
    }
}

/// Issue #1249: a scoped caller's page (a reach bound) of every user's codes
/// still reads `sign_in_codes_page` in order and stops at its limit when the
/// codes pass the reach test, with no scan of the table, for the plan made
/// for the values and for the generic plan. (When the caller manages few of
/// many codes the walk reads past the rest, a page's worth at a time: the
/// reach test cannot be indexed.)
#[tokio::test(flavor = "multi_thread")]
async fn a_scoped_page_of_every_users_codes_reads_an_index_range_and_stops_at_its_limit() {
    // Arrange: 100,000 codes with no catalog and not all-catalogs (inside
    // every reach), of one user.
    let db = with_catalogs().await;
    seed_user(&db.pool, "bob", None).await;
    sqlx::query(
        "INSERT INTO sign_in_codes (name, sha256, access, all_catalogs, actor, created_at, \
                                    expires_at, user_id) \
         SELECT 'bulk', decode(md5('s' || n::text) || md5(n::text || 's'), 'hex'), 'read', false, \
                'a', timestamptz '2026-01-01 00:00:00+00' + n * interval '1 second', \
                now() + interval '1 hour', (SELECT id FROM users WHERE name = 'bob') \
         FROM generate_series(1, 100000) AS n",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    assume_many_users(&db.pool).await;
    sqlx::query("ANALYZE sign_in_codes")
        .execute(&db.pool)
        .await
        .unwrap();
    let end = DateTime::from_timestamp(END_OF_TIME, 0).unwrap();
    let main = vec!["main".to_string()];

    for generic in [false, true] {
        // Act
        let mut conn = db.pool.acquire().await.unwrap();
        if generic {
            sqlx::query("SET plan_cache_mode = force_generic_plan")
                .execute(&mut *conn)
                .await
                .unwrap();
        }
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "PREPARE scoped (text, text[], timestamptz, text, bigint) AS {FILTERED_SQL}"
        )))
        .execute(&mut *conn)
        .await
        .unwrap();
        let plan = sqlx::query_scalar::<_, String>(sqlx::AssertSqlSafe(format!(
            "EXPLAIN (ANALYZE, BUFFERS, COSTS OFF, TIMING OFF) EXECUTE scoped \
             (NULL, ARRAY['main'], '{}', '', 101)",
            end.to_rfc3339()
        )))
        .fetch_all(&mut *conn)
        .await
        .unwrap()
        .join("\n");
        sqlx::query("DEALLOCATE scoped")
            .execute(&mut *conn)
            .await
            .unwrap();
        sqlx::query("RESET plan_cache_mode")
            .execute(&mut *conn)
            .await
            .unwrap();

        // Assert
        assert!(plan.contains("using sign_in_codes_page"), "{plan}");
        assert!(!plan.contains("Seq Scan on sign_in_codes"), "{plan}");
        let most = plan
            .lines()
            .filter(|line| line.contains("using sign_in_codes_page"))
            .map(rows_scanned)
            .max()
            .expect("the index scans");
        assert!(
            most <= 101,
            "generic {generic}: read more than a page:\n{plan}"
        );
    }
    // The same page through the function the route calls returns a page.
    let page = list_filtered(
        &db.pool,
        &CodeFilter {
            user_name: None,
            reaching: Some(&main),
            page: Some(CodePage {
                after: None,
                limit: 101,
            }),
        },
    )
    .await
    .unwrap();
    assert_eq!(page.len(), 101);
}
