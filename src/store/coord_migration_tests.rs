//! The coordination schema (agent coordination plan Task 1): what catalog
//! migration 0020 builds, its unique and partial indexes, and the cascades
//! that tie every `coord_*` table to its catalog.
//!
//! The tests run in both `OKF_TEST_STORE` modes through
//! [`crate::db::store_pool`].

use chrono::{DateTime, TimeZone, Utc};
use sqlx::PgPool;

use crate::db::{store_pool, test_db, TEST_TEAM};
use crate::labels::DisplayName;
use crate::store::audit::AuditActor;
use crate::store::catalogs::{self, NewCatalog};
use crate::store::coord::{mentions, rooms, sessions};

pub(super) fn now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 11, 12, 0, 0).unwrap()
}

/// Registers catalog `name` and returns its id.
pub(super) async fn catalog(accounts: &PgPool, name: &str) -> i64 {
    let new = NewCatalog {
        name,
        display_name: &DisplayName::default(),
        description: "",
        owner_team: TEST_TEAM,
    };
    catalogs::create(accounts, &new, &AuditActor::cli(), now())
        .await
        .unwrap()
        .id
}

/// Inserts a live room named `name` into catalog `id`, returning its id.
pub(super) async fn insert_room(store: &PgPool, id: i64, name: &str) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar(
        "INSERT INTO catalog.coord_rooms \
             (catalog_id, name, created_by, created_at, last_message_at) \
         VALUES ($1, $2, 'alice', $3, $3) RETURNING id",
    )
    .bind(id)
    .bind(name)
    .bind(now())
    .fetch_one(store)
    .await
}

/// Seeds one row in every `coord_*` table for catalog `id`.
pub(super) async fn seed_coordination(store: &PgPool, id: i64) {
    let session: i64 = sqlx::query_scalar(
        "INSERT INTO catalog.coord_sessions \
             (catalog_id, user_id, session_key, transport, label, last_seen) \
         VALUES ($1, 'alice', 'key-1', 'digest-1', 'alice-laptop', $2) RETURNING id",
    )
    .bind(id)
    .bind(now())
    .fetch_one(store)
    .await
    .unwrap();
    let room = insert_room(store, id, "outage-review").await.unwrap();
    sqlx::query(
        "INSERT INTO catalog.coord_members (room_id, user_id, joined_at) VALUES ($1, 'alice', $2)",
    )
    .bind(room)
    .bind(now())
    .execute(store)
    .await
    .unwrap();
    let message: i64 = sqlx::query_scalar(
        "INSERT INTO catalog.coord_messages (room_id, author_user_id, body, created_at) \
         VALUES ($1, 'alice', 'hello', $2) RETURNING id",
    )
    .bind(room)
    .bind(now())
    .fetch_one(store)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO catalog.coord_mentions (message_id, target_user_id, target_session_id) \
         VALUES ($1, 'bob', $2)",
    )
    .bind(message)
    .bind(session)
    .execute(store)
    .await
    .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn catalog_migration_adds_coordination_tables() {
    // Arrange
    let db = test_db().await;
    let store = store_pool(&db.pool);

    // Act
    let tables: Vec<String> = sqlx::query_scalar(
        "SELECT table_name::text FROM information_schema.tables \
         WHERE table_schema = 'catalog' AND table_name LIKE 'coord\\_%' ORDER BY 1",
    )
    .fetch_all(&store)
    .await
    .unwrap();
    let columns: Vec<(String, String, String, String)> = sqlx::query_as(
        "SELECT table_name::text, column_name::text, data_type::text, is_nullable::text \
         FROM information_schema.columns \
         WHERE table_schema = 'catalog' AND table_name LIKE 'coord\\_%' \
         ORDER BY table_name, ordinal_position",
    )
    .fetch_all(&store)
    .await
    .unwrap();
    let indexes: Vec<(String, String)> = sqlx::query_as(
        "SELECT indexname::text, indexdef::text FROM pg_indexes \
         WHERE schemaname = 'catalog' AND tablename LIKE 'coord\\_%' ORDER BY 1",
    )
    .fetch_all(&store)
    .await
    .unwrap();
    let foreign_keys: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT c.conrelid::regclass::text, c.confrelid::regclass::text, \
                pg_get_constraintdef(c.oid) \
         FROM pg_constraint c JOIN pg_class t ON t.oid = c.conrelid \
         JOIN pg_namespace n ON n.oid = t.relnamespace \
         WHERE c.contype = 'f' AND n.nspname = 'catalog' AND t.relname LIKE 'coord\\_%' \
         ORDER BY 1, 2",
    )
    .fetch_all(&store)
    .await
    .unwrap();

    // Assert: the five tables and their columns.
    assert_eq!(
        tables,
        [
            "coord_members",
            "coord_mentions",
            "coord_messages",
            "coord_rooms",
            "coord_sessions"
        ]
    );
    let has = |table: &str, name: &str, kind: &str, nullable: &str| {
        columns
            .iter()
            .any(|c| c == &(table.into(), name.into(), kind.into(), nullable.into()))
    };
    assert!(has("coord_sessions", "transport", "text", "YES"));
    assert!(has("coord_sessions", "noticed_message_id", "bigint", "NO"));
    assert!(has("coord_sessions", "noticed_mention_id", "bigint", "NO"));
    // Migration 0022 (issue #1618): the credential and the quiet watermark.
    assert!(has("coord_sessions", "credential", "text", "YES"));
    assert!(has(
        "coord_sessions",
        "noticed_abandoned_at",
        "timestamp with time zone",
        "YES"
    ));
    assert!(has(
        "coord_rooms",
        "archived_at",
        "timestamp with time zone",
        "YES"
    ));
    assert!(has("coord_rooms", "concept_path", "text", "YES"));
    assert!(has("coord_members", "read_cursor", "bigint", "NO"));
    assert!(has("coord_messages", "author_session_id", "bigint", "YES"));
    assert!(has("coord_mentions", "target_session_id", "bigint", "YES"));
    for column in ["orphaned_at", "target_last_seen"] {
        assert!(has(
            "coord_mentions",
            column,
            "timestamp with time zone",
            "YES"
        ));
    }
    assert!(has(
        "coord_mentions",
        "acknowledged_at",
        "timestamp with time zone",
        "YES"
    ));
    assert_eq!(columns.len(), 10 + 9 + 4 + 6 + 9);

    // Assert: the unique and partial indexes.
    let index = |name: &str| {
        &indexes
            .iter()
            .find(|(n, _)| n == name)
            .unwrap_or_else(|| panic!("no index {name}: {indexes:?}"))
            .1
    };
    assert!(index("coord_rooms_live_name").contains("UNIQUE"));
    assert!(index("coord_rooms_live_name").contains("archived_at IS NULL"));
    assert!(index("coord_sessions_transport").contains("UNIQUE"));
    assert!(index("coord_sessions_transport").contains("transport IS NOT NULL"));
    assert!(index("coord_mentions_open").contains("acknowledged_at IS NULL"));
    assert!(index("coord_mentions_session").contains("(target_session_id)"));
    // Migration 0021: the global indexes behind housekeeping's batches.
    assert!(index("coord_sessions_last_seen").contains("(last_seen)"));
    assert!(index("coord_rooms_idle").contains("(last_message_at) WHERE (archived_at IS NULL)"));
    assert!(index("coord_rooms_archived").contains("(archived_at) WHERE (archived_at IS NOT NULL)"));
    // Migrations 0022 and 0024 (issue #1618).
    assert!(index("coord_sessions_identity").contains("UNIQUE"));
    assert!(
        index("coord_sessions_identity").contains("(catalog_id, user_id, credential, session_key)")
    );
    assert!(
        index("coord_sessions_credential").contains("(credential) WHERE (credential IS NOT NULL)")
    );
    assert!(index("coord_mentions_open_message")
        .contains("(message_id) WHERE (acknowledged_at IS NULL)"));
    assert!(
        !indexes
            .iter()
            .any(|(name, _)| name == "coord_sessions_catalog_id_user_id_session_key_key"),
        "the per-user key constraint is gone: {indexes:?}"
    );

    // Assert: the cascade foreign keys.
    // `regclass` text drops the schema when it is on the search path, so
    // compare the table names without it.
    let cascades = |table: &str, target: &str| {
        foreign_keys.iter().any(|(t, to, def)| {
            t.trim_start_matches("catalog.") == table
                && to.trim_start_matches("catalog.") == target
                && def.contains("ON DELETE CASCADE")
        })
    };
    assert!(cascades("coord_sessions", "catalog_state"));
    assert!(cascades("coord_rooms", "catalog_state"));
    assert!(cascades("coord_members", "coord_rooms"));
    assert!(cascades("coord_messages", "coord_rooms"));
    assert!(cascades("coord_mentions", "coord_messages"));
    // Issue #1618: a deleted identity's mentions become mentions of its user.
    assert!(!cascades("coord_mentions", "coord_sessions"));
    assert!(foreign_keys.iter().any(|(t, to, def)| {
        t.trim_start_matches("catalog.") == "coord_mentions"
            && to.trim_start_matches("catalog.") == "coord_sessions"
            && def.contains("ON DELETE SET NULL")
            && !def.contains("NOT VALID")
    }));
    assert_eq!(foreign_keys.len(), 6, "{foreign_keys:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_second_live_room_with_the_same_name_is_refused_but_an_archived_one_is_not() {
    // Arrange
    let db = test_db().await;
    let store = store_pool(&db.pool);
    let id = catalog(&db.pool, "pg").await;
    let other = catalog(&db.pool, "other").await;
    let first = insert_room(&store, id, "outage-review").await.unwrap();

    // Act and assert: a live twin is refused, in the catalog only.
    let twin = insert_room(&store, id, "outage-review").await;
    assert!(
        matches!(&twin, Err(sqlx::Error::Database(e)) if e.is_unique_violation()),
        "{twin:?}"
    );
    insert_room(&store, other, "outage-review").await.unwrap();

    // Archiving frees the name, and an archived room may repeat it.
    sqlx::query("UPDATE catalog.coord_rooms SET archived_at = $2 WHERE id = $1")
        .bind(first)
        .bind(now())
        .execute(&store)
        .await
        .unwrap();
    let second = insert_room(&store, id, "outage-review").await.unwrap();
    sqlx::query("UPDATE catalog.coord_rooms SET archived_at = $2 WHERE id = $1")
        .bind(second)
        .bind(now())
        .execute(&store)
        .await
        .unwrap();
    let live: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM catalog.coord_rooms WHERE catalog_id = $1 AND archived_at IS NULL",
    )
    .bind(id)
    .fetch_one(&store)
    .await
    .unwrap();
    assert_eq!(live, 0);
}

/// P2: one session per connection, per user and catalog.
#[tokio::test(flavor = "multi_thread")]
async fn a_transport_digest_binds_to_one_session_per_user_and_catalog() {
    // Arrange
    let db = test_db().await;
    let store = store_pool(&db.pool);
    let id = catalog(&db.pool, "pg").await;
    let insert = |user: &'static str, key: &'static str, transport: Option<&'static str>| {
        sqlx::query(
            "INSERT INTO catalog.coord_sessions \
                 (catalog_id, user_id, session_key, transport, label, last_seen) \
             VALUES ($1, $2, $3, $4, 'agent', $5)",
        )
        .bind(id)
        .bind(user)
        .bind(key)
        .bind(transport)
        .bind(now())
        .execute(&store)
    };

    // Act and assert
    insert("alice", "a", Some("digest")).await.unwrap();
    let again = insert("alice", "b", Some("digest")).await;
    assert!(
        matches!(&again, Err(sqlx::Error::Database(e)) if e.is_unique_violation()),
        "{again:?}"
    );
    insert("alice", "c", None).await.unwrap();
    insert("alice", "d", None).await.unwrap();
    insert("bob", "a", Some("digest")).await.unwrap();
}

/// How [`plan_of`] binds a statement's parameters.
#[derive(Clone, Copy)]
enum Binds {
    /// `($1 cutoff, $2 limit)`.
    CutoffLimit,
    /// `($1 cutoff, $2 now, $3 limit)`: the archive statement.
    CutoffNowLimit,
    /// `($1 cutoff, $2 limit, $3 now)`: the identity prune, which stamps the
    /// deleted identities' mentions with `now`.
    CutoffLimitNow,
}

/// The plan of `sql` bound as `binds` says, with sequential scans off so the
/// planner shows the index it would use on a large table.
async fn plan_of(store: &PgPool, sql: &str, binds: Binds) -> String {
    let mut tx = store.begin().await.unwrap();
    sqlx::query("SET LOCAL enable_seqscan = off")
        .execute(&mut *tx)
        .await
        .unwrap();
    // `AssertSqlSafe`: the statement is the crate's own constant.
    let mut query = sqlx::query_scalar::<_, String>(sqlx::AssertSqlSafe(format!("EXPLAIN {sql}")));
    query = query.bind(now());
    query = match binds {
        Binds::CutoffLimit => query.bind(500_i64),
        Binds::CutoffNowLimit => query.bind(now()).bind(500_i64),
        Binds::CutoffLimitNow => query.bind(500_i64).bind(now()),
    };
    let plan = query.fetch_all(&mut *tx).await.unwrap();
    tx.rollback().await.unwrap();
    plan.join("\n")
}

/// Housekeeping's three store-wide batches name no catalog, so each needs an
/// index that does not lead with `catalog_id` (migration 0021): otherwise
/// every small batch scans and sorts the store's whole table and `LIMIT`
/// bounds only the writes. With several catalogs' rows in the tables and
/// sequential scans off, the planner picks the new index and needs no sort.
#[tokio::test(flavor = "multi_thread")]
async fn housekeeping_batches_use_global_indexes_on_multi_catalog_data() {
    // Arrange: three catalogs, a few thousand rows, a small old share.
    let db = test_db().await;
    let store = store_pool(&db.pool);
    for name in ["one", "two", "three"] {
        let id = catalog(&db.pool, name).await;
        sqlx::query(
            "INSERT INTO catalog.coord_sessions (catalog_id, user_id, session_key, label, last_seen) \
             SELECT $1, 'alice', 'key-' || n, 'alice', \
                    $2 - make_interval(hours => CASE WHEN n % 50 = 0 THEN 48 ELSE 1 END) \
             FROM generate_series(1, 2000) AS n",
        )
        .bind(id)
        .bind(now())
        .execute(&store)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO catalog.coord_rooms \
                 (catalog_id, name, created_by, created_at, last_message_at, archived_at) \
             SELECT $1, 'room-' || n, 'alice', $2, \
                    $2 - make_interval(days => CASE WHEN n % 50 = 0 THEN 60 ELSE 1 END), \
                    CASE WHEN n % 4 = 0 THEN $2 - make_interval(days => n % 200) END \
             FROM generate_series(1, 2000) AS n",
        )
        .bind(id)
        .bind(now())
        .execute(&store)
        .await
        .unwrap();
    }
    sqlx::query("ANALYZE catalog.coord_sessions, catalog.coord_rooms")
        .execute(&store)
        .await
        .unwrap();

    // Act
    let sessions = plan_of(&store, sessions::PRUNE_SQL, Binds::CutoffLimitNow).await;
    let archive = plan_of(&store, rooms::AUTO_ARCHIVE_SQL, Binds::CutoffNowLimit).await;
    let purge = plan_of(&store, rooms::PURGE_ARCHIVED_SQL, Binds::CutoffLimit).await;

    // Assert: each reads its own index in order, with no sort of the table.
    for (plan, index) in [
        (&sessions, "coord_sessions_last_seen"),
        (&archive, "coord_rooms_idle"),
        (&purge, "coord_rooms_archived"),
    ] {
        assert!(plan.contains(index), "{index} not used:\n{plan}");
        assert!(!plan.contains("Sort"), "{index} plan sorts:\n{plan}");
    }
    // The deleted identities' open mentions are stamped through the index on
    // their target (review of PR #1621).
    assert!(sessions.contains("coord_mentions_session"), "{sessions}");
}

/// Issue #1618's two new store-wide batches name no catalog either: the
/// ended-credential delete reads `coord_sessions_credential` (migration 0022)
/// and the mention-retention delete reads the open mentions in message order
/// from `coord_mentions_open_message` (0024), each with no sort of the table.
#[tokio::test(flavor = "multi_thread")]
async fn issue_1618_batches_use_their_indexes_on_multi_catalog_data() {
    // Arrange: three catalogs, each with identities of many credentials and a
    // room of messages whose mentions are mostly acknowledged.
    let db = test_db().await;
    let store = store_pool(&db.pool);
    for name in ["one", "two", "three"] {
        let id = catalog(&db.pool, name).await;
        sqlx::query(
            "INSERT INTO catalog.coord_sessions \
                 (catalog_id, user_id, credential, session_key, label, last_seen) \
             SELECT $1, 'alice', 'cred-' || n, '', 'alice', $2 \
             FROM generate_series(1, 2000) AS n",
        )
        .bind(id)
        .bind(now())
        .execute(&store)
        .await
        .unwrap();
        let room = insert_room(&store, id, "outage-review").await.unwrap();
        sqlx::query(
            "WITH m AS ( \
                 INSERT INTO catalog.coord_messages (room_id, author_user_id, body, created_at) \
                 SELECT $1, 'alice', 'hello', \
                        $2 - make_interval(days => CASE WHEN n % 50 = 0 THEN 40 ELSE 1 END) \
                 FROM generate_series(1, 2000) AS n RETURNING id) \
             INSERT INTO catalog.coord_mentions (message_id, target_user_id, acknowledged_at) \
             SELECT id, 'bob', CASE WHEN id % 10 <> 0 THEN $2 END FROM m",
        )
        .bind(room)
        .bind(now())
        .execute(&store)
        .await
        .unwrap();
    }
    sqlx::query("ANALYZE catalog.coord_sessions, catalog.coord_messages, catalog.coord_mentions")
        .execute(&store)
        .await
        .unwrap();

    // Act
    let mentions = plan_of(&store, mentions::PRUNE_SQL, Binds::CutoffLimit).await;
    let mut tx = store.begin().await.unwrap();
    sqlx::query("SET LOCAL enable_seqscan = off")
        .execute(&mut *tx)
        .await
        .unwrap();
    let credentials = sqlx::query_scalar::<_, String>(sqlx::AssertSqlSafe(format!(
        "EXPLAIN {}",
        sessions::DELETE_CREDENTIALS_SQL
    )))
    .bind(vec!["cred-7".to_string(), "cred-9".to_string()])
    .bind(500_i64)
    .bind(now())
    .fetch_all(&mut *tx)
    .await
    .unwrap()
    .join("\n");
    tx.rollback().await.unwrap();

    // Assert
    for (plan, index) in [
        (&credentials, "coord_sessions_credential"),
        (&mentions, "coord_mentions_open_message"),
    ] {
        assert!(plan.contains(index), "{index} not used:\n{plan}");
        assert!(!plan.contains("Sort"), "{index} plan sorts:\n{plan}");
    }
    assert!(
        credentials.contains("coord_mentions_session"),
        "{credentials}"
    );
}

/// Migration 0022: one identity per catalog, user, credential and key, so
/// two connections on one credential share it, and the same key under
/// another credential is another identity.
#[tokio::test(flavor = "multi_thread")]
async fn an_identity_is_unique_per_credential_and_key() {
    // Arrange
    let db = test_db().await;
    let store = store_pool(&db.pool);
    let id = catalog(&db.pool, "pg").await;
    let insert = |credential: &'static str, key: &'static str| {
        sqlx::query(
            "INSERT INTO catalog.coord_sessions \
                 (catalog_id, user_id, credential, session_key, label, last_seen) \
             VALUES ($1, 'alice', $2, $3, 'alice', $4)",
        )
        .bind(id)
        .bind(credential)
        .bind(key)
        .bind(now())
        .execute(&store)
    };

    // Act
    insert("cred-1", "").await.unwrap();
    let twin = insert("cred-1", "").await;
    insert("cred-2", "").await.unwrap();
    insert("cred-1", "worker").await.unwrap();

    // Assert
    assert!(
        matches!(&twin, Err(sqlx::Error::Database(e)) if e.is_unique_violation()),
        "{twin:?}"
    );
    let valid: bool = sqlx::query_scalar(
        "SELECT bool_and(i.indisvalid) FROM pg_index i \
         JOIN pg_class c ON c.oid = i.indexrelid \
         WHERE c.relname IN ('coord_sessions_identity', 'coord_sessions_credential', \
                             'coord_mentions_open_message')",
    )
    .fetch_one(&store)
    .await
    .unwrap();
    assert!(valid);
}
