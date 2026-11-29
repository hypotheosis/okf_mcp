//! The keyset pages of `list_filtered` (issue #1081): the cursor, the order,
//! and that each page reads an index range, not the whole table.
use super::*;
use crate::db::{test_db, TEST_TEAM};
use crate::store::users::tests::seed_user;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use sqlx::PgPool;

/// A database holding catalogs `main` and `other`.
async fn with_catalogs() -> crate::db::pg_support::TestDb {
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
        .expect("create a catalog");
    }
    db
}

/// Inserts `count` revoked keys of `user` straight into the table (every
/// catalog, read), named `name` and acted as `a0`..`a6` in turn, one second
/// apart from 2026-01-01; `ties` gives them all that one creation time. They
/// are revoked so that many may share a name and actor, as a revoked key may.
async fn bulk(pool: &PgPool, user: &str, name: &str, count: i32, ties: bool) {
    // `decode(md5 || md5, 'hex')` is a 32-byte value, unique per `n` and name.
    sqlx::query(
        "INSERT INTO api_keys (name, sha256, access, all_catalogs, actor, created_at, revoked_at, \
                              user_id) \
         SELECT $2, decode(md5($1 || $2 || n::text) || md5(n::text || $2 || $1), 'hex'), 'read', true, \
                'a' || (n % 7), \
                CASE WHEN $4 THEN timestamptz '2026-01-01 00:00:00+00' \
                     ELSE timestamptz '2026-01-01 00:00:00+00' + n * interval '1 second' END, \
                timestamptz '2026-02-01 00:00:00+00', \
                (SELECT id FROM users WHERE name = $1) \
         FROM generate_series(1, $3) AS n",
    )
    .bind(user)
    .bind(name)
    .bind(count)
    .bind(ties)
    .execute(pool)
    .await
    .expect("insert keys");
}

/// Walks `filter` a page of `limit` at a time, as the routes do.
async fn walk(pool: &PgPool, filter: KeyFilter<'_>, limit: i64) -> Vec<KeyRecord> {
    let mut all = Vec::new();
    let mut after: Option<KeyCursor> = None;
    for _ in 0..1000 {
        let page = list_filtered(
            pool,
            &KeyFilter {
                page: Some(KeyPage {
                    after: after.as_ref(),
                    limit,
                }),
                ..filter
            },
        )
        .await
        .expect("a page");
        let more = page.len() as i64 == limit;
        after = page.last().map(KeyCursor::of);
        all.extend(page);
        if !more {
            return all;
        }
    }
    panic!("a walk that does not end");
}

#[tokio::test(flavor = "multi_thread")]
async fn pages_walk_the_order_of_list_with_no_gap_or_repeat_even_through_ties() {
    // Arrange: keys sharing names, actors and creation times, of two users.
    let db = with_catalogs().await;
    seed_user(&db.pool, "alice", None).await;
    seed_user(&db.pool, "bob", None).await;
    bulk(&db.pool, "alice", "shared", 25, true).await;
    bulk(&db.pool, "bob", "shared", 25, true).await;
    bulk(&db.pool, "bob", "other-name", 10, false).await;
    let all = list(&db.pool).await.unwrap();

    // Act and assert: every page size reproduces the whole listing, and a
    // user's, in the same order.
    for limit in [1, 2, 7, 25, 60, 61, 1000] {
        let walked = walk(&db.pool, KeyFilter::default(), limit).await;
        assert_eq!(walked, all, "limit {limit}");
    }
    let bobs: Vec<_> = all
        .iter()
        .filter(|record| record.user.as_deref() == Some("bob"))
        .cloned()
        .collect();
    let by_name = walk(
        &db.pool,
        KeyFilter {
            user_name: Some("bob"),
            ..Default::default()
        },
        4,
    )
    .await;
    assert_eq!(by_name, bobs);
    let id: String = sqlx::query_scalar("SELECT id FROM users WHERE name = 'bob'")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    let by_id = walk(
        &db.pool,
        KeyFilter {
            user_id: Some(&id),
            ..Default::default()
        },
        3,
    )
    .await;
    assert_eq!(by_id, bobs);
    assert_eq!(bobs.len(), 35);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_page_keeps_the_kind_and_reach_filters() {
    // Arrange: keys inside and beyond reach.
    let db = with_catalogs().await;
    seed_user(&db.pool, "alice", None).await;
    let main = ["main".to_string()];
    let both = ["main".to_string(), "other".to_string()];
    for index in 0..6 {
        let name = format!("inside-{index}");
        let beyond = format!("beyond-{index}");
        for (name, grants) in [(&name, &main[..]), (&beyond, &both[..])] {
            create_with_id(
                &db.pool,
                &NewKey {
                    name,
                    access: Access::Read,
                    maintenance_report: false,
                    grants: Grants::Catalogs(grants),
                    default_catalog: None,
                    actor: name,
                    user: "alice",
                    self_issued: false,
                    expires_at: None,
                    levels: &[],
                },
                &AuditActor::cli(),
                Utc::now(),
            )
            .await
            .expect("create");
        }
    }

    // Act
    let walked = walk(
        &db.pool,
        KeyFilter {
            reaching: Some(&main),
            kind: Some(KeyKind::Key),
            ..Default::default()
        },
        2,
    )
    .await;

    // Assert: only the six inside, on every page.
    let names: Vec<_> = walked.iter().map(|record| record.name.as_str()).collect();
    assert_eq!(
        names,
        ["inside-0", "inside-1", "inside-2", "inside-3", "inside-4", "inside-5"]
    );
}

#[test]
fn a_cursor_round_trips_and_only_one_this_server_gave_parses() {
    // Arrange
    let record = KeyRecord {
        id: "id-1".into(),
        name: "name".into(),
        sha256: None,
        access: Access::Read,
        provisioner: false,
        maintenance_report: false,
        all_catalogs: true,
        catalogs: Vec::new(),
        catalog_access: BTreeMap::new(),
        default_catalog: None,
        actor: "actor".into(),
        created_at: "2026-11-18T12:00:00.123456Z".parse().unwrap(),
        revoked_at: None,
        expires_at: None,
        kind: KeyKind::Key,
        client_id: None,
        client_name: None,
        user: None,
        user_id: None,
        self_issued: false,
        last_activity: None,
    };
    let cursor = KeyCursor::of(&record);
    let text = cursor.encode();

    // Act and assert: round trip, whitespace and the empty value.
    assert_eq!(KeyCursor::parse(Some(&text)).unwrap(), Some(cursor));
    assert_eq!(
        KeyCursor::parse(Some(&format!(" {text}\n")))
            .unwrap()
            .unwrap(),
        KeyCursor::of(&record)
    );
    assert_eq!(KeyCursor::parse(None).unwrap(), None);
    assert_eq!(KeyCursor::parse(Some("")).unwrap(), None);
    // Everything else is the same 400 the catalog listings give.
    let encode = |json: &str| URL_SAFE_NO_PAD.encode(json);
    let refused = [
        "not a cursor".to_string(),
        "!!".to_string(),
        encode("garbage"),
        encode("[]"),
        // Valid, but not the one spelling this server gives.
        encode("[ \"a\", \"b\", 1, \"c\" ]"),
        // A NUL cannot be bound.
        encode("[\"a\\u0000\",\"b\",1,\"c\"]"),
        encode("[\"a\",\"b\",1,\"\\u0000\"]"),
        // A time Postgres cannot hold.
        encode("[\"a\",\"b\",9223372036854775807,\"c\"]"),
        encode("[\"a\",\"b\",-62167219200000001,\"c\"]"),
        "A".repeat(5000),
    ];
    for text in refused {
        let error = KeyCursor::parse(Some(&text)).expect_err(&text[..text.len().min(40)]);
        assert!(
            matches!(&error, OkfError::InvalidPath { path, .. } if path == "after"),
            "{error:?}"
        );
    }
}

/// A key record named `name` and acted as `actor`, with the id `id`.
fn record_of(name: &str, actor: &str, id: &str) -> KeyRecord {
    KeyRecord {
        id: id.into(),
        name: name.into(),
        sha256: None,
        access: Access::Read,
        provisioner: false,
        maintenance_report: false,
        all_catalogs: true,
        catalogs: Vec::new(),
        catalog_access: BTreeMap::new(),
        default_catalog: None,
        actor: actor.into(),
        created_at: "2026-11-18T12:00:00.123456Z".parse().unwrap(),
        revoked_at: None,
        expires_at: None,
        kind: KeyKind::Key,
        client_id: None,
        client_name: None,
        user: None,
        user_id: None,
        self_issued: false,
        last_activity: None,
    }
}

#[test]
fn every_cursor_over_the_valid_name_and_actor_sizes_is_accepted() {
    // Arrange: every name length, with the actor spelt as the longest JSON
    // escape (a control character, six bytes) and as the longest UTF-8
    // (four bytes), at every length, and a longest id.
    let id = "i".repeat(MAX_NAME_LEN);
    for name_len in 1..=MAX_NAME_LEN {
        let name = "n".repeat(name_len);
        for actor_len in 0..=MAX_ACTOR_CHARS {
            for unit in ['\u{1}', '\u{1F600}', 'a'] {
                let actor: String = std::iter::repeat_n(unit, actor_len).collect();
                let cursor = KeyCursor::of(&record_of(&name, &actor, &id));

                // Act and assert: what the server emits is what it accepts.
                assert_eq!(
                    KeyCursor::parse(Some(&cursor.encode())).expect("an emitted cursor"),
                    Some(cursor),
                    "name {name_len}, actor {actor_len} of {unit:?}"
                );
            }
        }
    }
}

#[test]
fn names_and_actors_past_the_limits_are_refused_at_creation() {
    assert!(is_valid_name(&"n".repeat(MAX_NAME_LEN)));
    assert!(!is_valid_name(&"n".repeat(MAX_NAME_LEN + 1)));
    assert!(check_actor(&"\u{1F600}".repeat(MAX_ACTOR_CHARS)).is_ok());
    assert!(check_actor(&"a".repeat(MAX_ACTOR_CHARS + 1)).is_err());
}

#[test]
fn an_oauth_grant_name_is_cut_to_the_name_limit_keeping_its_suffix() {
    let suffix = "1a2b3c4d";
    let host = "h".repeat(1500);
    for lead in [
        "laptop".to_string(),
        "l".repeat(MAX_NAME_LEN),
        "l".repeat(MAX_NAME_LEN - 5),
    ] {
        let name = bounded_grant_name(&lead, &host, suffix);
        assert!(name.len() <= MAX_NAME_LEN, "{lead:.8}: {}", name.len());
        assert!(is_valid_name(&name));
        assert!(name.ends_with(&format!("-{suffix}")));
    }
    assert_eq!(
        bounded_grant_name("laptop", "client.example.com", suffix),
        "laptop.client.example.com-1a2b3c4d"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_page_ending_at_the_longest_name_and_actor_continues_from_its_cursor() {
    // Arrange: a key with the longest valid name and actor, then a later one.
    let db = with_catalogs().await;
    seed_user(&db.pool, "alice", None).await;
    let long_name = "a".repeat(MAX_NAME_LEN);
    let long_actor = "\u{1}".repeat(MAX_ACTOR_CHARS);
    for (name, actor, n) in [(long_name.as_str(), long_actor.as_str(), 1), ("b", "x", 2)] {
        sqlx::query(
            "INSERT INTO api_keys (name, sha256, access, all_catalogs, actor, created_at, \
                                  revoked_at, user_id) \
             VALUES ($1, decode(md5($3::text) || md5($1), 'hex'), 'read', true, $2, now(), now(), \
                     (SELECT id FROM users WHERE name = 'alice'))",
        )
        .bind(name)
        .bind(actor)
        .bind(n)
        .execute(&db.pool)
        .await
        .expect("insert a key");
    }
    let page = |after: Option<KeyCursor>| {
        let pool = db.pool.clone();
        async move {
            list_filtered(
                &pool,
                &KeyFilter {
                    page: Some(KeyPage {
                        after: after.as_ref(),
                        limit: 1,
                    }),
                    ..Default::default()
                },
            )
            .await
            .expect("a page")
        }
    };

    // Act: the first page ends at the long key; follow the text it emits.
    let first = page(None).await;
    let emitted = KeyCursor::of(&first[0]).encode();
    let followed = KeyCursor::parse(Some(&emitted)).expect("the emitted cursor is accepted");
    let second = page(followed).await;

    // Assert
    assert_eq!(first[0].name, long_name);
    assert_eq!(first[0].actor, long_actor);
    assert_eq!(second.len(), 1);
    assert_eq!(second[0].name, "b");
}

/// The statement as `list_filtered` binds it, explained with `ANALYZE`, on a
/// connection that plans it as the pool's cached statements do after their
/// fifth use (`generic`), or as this call's values give it.
async fn plan_of(
    pool: &PgPool,
    sql: &'static str,
    user: Option<&str>,
    after: &KeyCursor,
    limit: i64,
    generic: bool,
) -> String {
    let KeyCursor(name, actor, micros, id) = after;
    let created_at = DateTime::from_timestamp_micros(*micros).unwrap();
    let mut conn = pool.acquire().await.expect("a connection");
    if generic {
        sqlx::query("SET plan_cache_mode = force_generic_plan")
            .execute(&mut *conn)
            .await
            .unwrap();
        // A prepared statement, so `EXPLAIN EXECUTE` shows the generic plan
        // (an `EXPLAIN` with bound values always plans for them). The values
        // are this test's own, so they are written into the text.
        let prepare = sqlx::AssertSqlSafe(format!(
            "PREPARE page (text, text, text[], text, text, timestamptz, text, bigint) AS {sql}"
        ));
        sqlx::query(prepare).execute(&mut *conn).await.unwrap();
        let user = user.map_or("NULL::text".to_string(), |user| format!("'{user}'"));
        let created = created_at.to_rfc3339();
        let explain = sqlx::AssertSqlSafe(format!(
            "EXPLAIN (ANALYZE, BUFFERS, COSTS OFF, TIMING OFF) EXECUTE page \
             ({user}, NULL, NULL, '{name}', '{actor}', '{created}', '{id}', {limit})"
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
        return rows.join("\n");
    }
    let explain = sqlx::AssertSqlSafe(format!(
        "EXPLAIN (ANALYZE, BUFFERS, COSTS OFF, TIMING OFF) {sql}"
    ));
    let rows = sqlx::query_scalar::<_, String>(explain)
        .bind(user)
        .bind(None::<&str>)
        .bind(None::<Vec<String>>)
        .bind(name)
        .bind(actor)
        .bind(created_at)
        .bind(id)
        .bind(limit)
        .fetch_all(&mut *conn)
        .await
        .unwrap();
    rows.join("\n")
}

/// The `rows=` the plan's line for `node` reports, summed over its loops.
fn rows_of(plan: &str, node: &str) -> u64 {
    let line = plan
        .lines()
        .find(|line| line.contains(node))
        .unwrap_or_else(|| panic!("no `{node}` in\n{plan}"));
    let after = line.split("rows=").nth(1).expect("a rows count");
    after
        .split(|c: char| !c.is_ascii_digit())
        .next()
        .and_then(|digits| digits.parse().ok())
        .expect("a number")
}

/// Issue #1081: with many keys, a page of all keys or of one user's keys
/// reads a range of an index in the listing's order, stops at its limit, and
/// does not scan or sort the table, whether the statement is planned for the
/// call's values or generically.
#[tokio::test(flavor = "multi_thread")]
async fn each_page_reads_an_index_range_not_the_whole_table() {
    // Arrange: 20,000 keys of one user, 3,000 of another, and 12 of a third.
    // `bob` is most of the table, so a page of his may come from the table's
    // own order; `carol` is a small share, so hers must come from her index.
    let db = with_catalogs().await;
    for user in ["alice", "bob", "carol"] {
        seed_user(&db.pool, user, None).await;
    }
    bulk(&db.pool, "bob", "bulk", 20_000, false).await;
    bulk(&db.pool, "carol", "bulk", 3_000, false).await;
    bulk(&db.pool, "alice", "mine", 12, false).await;
    sqlx::query("ANALYZE api_keys")
        .execute(&db.pool)
        .await
        .unwrap();
    // A position in the middle of bob's range, as page 100 of the walk has.
    let middle = walk_to(&db.pool, None, 5_000).await;
    let in_carols = walk_to(&db.pool, Some("carol"), 1_000).await;
    let user_id: String = sqlx::query_scalar("SELECT id FROM users WHERE name = 'carol'")
        .fetch_one(&db.pool)
        .await
        .unwrap();

    for generic in [false, true] {
        // Act
        let everyone = plan_of(&db.pool, FILTERED_SQL, None, &middle, 101, generic).await;
        let by_id = plan_of(
            &db.pool,
            FILTERED_BY_USER_ID_SQL,
            Some(&user_id),
            &in_carols,
            101,
            generic,
        )
        .await;
        let by_name = plan_of(
            &db.pool,
            FILTERED_BY_USER_NAME_SQL,
            Some("carol"),
            &in_carols,
            101,
            generic,
        )
        .await;

        // Assert: the id page comes from an index in the listing's order, in
        // at most the 101 rows asked for, with no scan of the table.
        for (plan, index) in [
            (&everyone, "api_keys_page"),
            (&by_id, "api_keys_user_page"),
            (&by_name, "api_keys_user_page"),
        ] {
            let node = format!("Index Only Scan using {index}");
            let node = if plan.contains(&node) {
                node
            } else {
                format!("Index Scan using {index}")
            };
            assert!(plan.contains(&node), "generic {generic}: {plan}");
            assert_eq!(rows_of(plan, &node), 101, "generic {generic}: {plan}");
            assert!(
                !plan.contains("Seq Scan on api_keys"),
                "generic {generic}: {plan}"
            );
            // The one sort is of the page's own rows, after the limit.
            assert!(plan.contains("Limit"), "generic {generic}: {plan}");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_page_deep_inside_a_group_of_equal_names_actors_and_times_does_not_rescan_it() {
    // Arrange: 30,000 keys of one user sharing a name and a creation time, in
    // seven actors, and the cursor deep inside one actor's group of ties.
    let db = with_catalogs().await;
    for user in ["alice", "bob"] {
        seed_user(&db.pool, user, None).await;
    }
    bulk(&db.pool, "bob", "tied", 30_000, true).await;
    bulk(&db.pool, "alice", "mine", 12, false).await;
    sqlx::query("ANALYZE api_keys")
        .execute(&db.pool)
        .await
        .unwrap();
    let (actor, id): (String, String) = sqlx::query_as(
        "SELECT actor, id FROM api_keys WHERE actor = 'a3' AND name = 'tied' \
         ORDER BY id OFFSET 2000 LIMIT 1",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    let created: DateTime<Utc> = "2026-01-01T00:00:00Z".parse().unwrap();
    let deep = KeyCursor("tied".into(), actor, created.timestamp_micros(), id);
    let user_id: String = sqlx::query_scalar("SELECT id FROM users WHERE name = 'bob'")
        .fetch_one(&db.pool)
        .await
        .unwrap();

    for generic in [false, true] {
        // Act
        let everyone = plan_of(&db.pool, FILTERED_SQL, None, &deep, 101, generic).await;
        let by_id = plan_of(
            &db.pool,
            FILTERED_BY_USER_ID_SQL,
            Some(&user_id),
            &deep,
            101,
            generic,
        )
        .await;

        // Assert: the row comparison is one index condition, so nothing is
        // read and thrown away, and the pages touched stay a page's worth.
        for plan in [&everyone, &by_id] {
            assert!(!plan.contains("Rows Removed by Filter"), "{plan}");
            assert!(!plan.contains("Seq Scan on api_keys"), "{plan}");
            assert!(buffers_of(plan) < 1_500, "generic {generic}: {plan}");
        }
    }
}

/// The buffers (hit and read) the whole of an `EXPLAIN (BUFFERS)` plan
/// touched: its first `Buffers:` line is the root node's.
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

/// The position of the `skip`th key of the whole listing, or of `user`'s.
async fn walk_to(pool: &PgPool, user: Option<&str>, skip: i64) -> KeyCursor {
    let row: KeyRow = sqlx::query_as(concat!(
        select_key_records!("", "WHERE $1::text IS NULL OR u.name = $1"),
        " ORDER BY k.name, k.actor, k.created_at, k.id OFFSET $2 LIMIT 1"
    ))
    .bind(user)
    .bind(skip)
    .fetch_one(pool)
    .await
    .expect("the key at that position");
    KeyCursor::of(&KeyRecord::try_from(row).unwrap())
}
