//! The attachment schema and classification of attachments plan Task 3: what
//! catalog migrations 0009 to 0018 build, that no existing catalog is ready
//! for attachments (decision P9), and that `documents.kind` can say
//! `attachment` only for a ready catalog's attachment paths.
//!
//! The catalog-store tests run in both `OKF_TEST_STORE` modes through
//! [`crate::db::store_pool`]. The one that replays the migrations by hand
//! needs a database of its own and so runs on a bare one.

use chrono::{DateTime, TimeZone, Utc};
use sqlx::PgPool;

use crate::db::{store_pool, test_db, CATALOG_MIGRATOR, TEST_TEAM};
use crate::labels::DisplayName;
use crate::okf::snapshot::DocKind;
use crate::okf::workspace::StoredFile;
use crate::store::audit::AuditActor;
use crate::store::catalogs::{self, NewCatalog};
use crate::store::documents::{write_document, Derived, DocumentWrite};

fn now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 1, 12, 0, 0).unwrap()
}

/// Registers catalog `name` and returns its id.
async fn catalog(accounts: &PgPool, name: &str) -> i64 {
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

/// Writes `path` into catalog `id` with the columns `derived` says.
async fn write(store: &PgPool, id: i64, path: &str, derived: &Derived) {
    let write = DocumentWrite {
        catalog_id: id,
        path,
        revision: 1,
        actor: "tester",
        now: now(),
    };
    let file = StoredFile {
        content: b"{}".to_vec(),
        executable: false,
    };
    let mut conn = store.acquire().await.unwrap();
    write_document(&mut *conn, &write, &file, derived)
        .await
        .unwrap();
}

/// The `documents.kind` stored at `path`.
async fn stored_kind(store: &PgPool, id: i64, path: &str) -> Option<String> {
    sqlx::query_scalar("SELECT kind FROM catalog.documents WHERE catalog_id = $1 AND path = $2")
        .bind(id)
        .bind(path)
        .fetch_one(store)
        .await
        .unwrap()
}

/// Catalog migration 0017 (Task 15): the receipt of an admin purge, one per
/// request and catalog, gone with its catalog.
#[tokio::test(flavor = "multi_thread")]
async fn the_purge_receipt_table_is_keyed_by_request_and_catalog_and_follows_its_catalog() {
    let db = test_db().await;
    let store = store_pool(&db.pool);

    let columns: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT column_name::text, data_type::text, is_nullable::text \
         FROM information_schema.columns \
         WHERE table_schema = 'catalog' AND table_name = 'attachment_purge_receipts' \
         ORDER BY ordinal_position",
    )
    .fetch_all(&store)
    .await
    .unwrap();
    let constraints: Vec<String> = sqlx::query_scalar(
        "SELECT pg_get_constraintdef(oid) FROM pg_constraint \
         WHERE conrelid = 'catalog.attachment_purge_receipts'::regclass ORDER BY 1",
    )
    .fetch_all(&store)
    .await
    .unwrap();

    let column = |name: &str, kind: &str| (name.to_string(), kind.to_string(), "NO".to_string());
    assert_eq!(
        columns,
        [
            column("purge_id", "uuid"),
            column("catalog_id", "bigint"),
            column("report", "jsonb"),
            column("created_at", "timestamp with time zone"),
        ]
    );
    assert!(
        constraints
            .iter()
            .any(|def| def == "PRIMARY KEY (purge_id, catalog_id)"),
        "{constraints:?}"
    );
    assert!(
        constraints
            .iter()
            .any(|def| def.contains("catalog_state(id) ON DELETE CASCADE")),
        "{constraints:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn catalog_migration_adds_attachment_tables() {
    let db = test_db().await;
    let store = store_pool(&db.pool);

    let tables: Vec<String> = sqlx::query_scalar(
        "SELECT table_name::text FROM information_schema.tables \
         WHERE table_schema = 'catalog' AND table_name LIKE 'attachment%' ORDER BY 1",
    )
    .fetch_all(&store)
    .await
    .unwrap();
    let columns: Vec<(String, String, String, String)> = sqlx::query_as(
        "SELECT table_name::text, column_name::text, data_type::text, is_nullable::text \
         FROM information_schema.columns \
         WHERE table_schema = 'catalog' AND column_name IN \
             ('attachments_ready_at', 'attachment_manifest') ORDER BY 1, 2",
    )
    .fetch_all(&store)
    .await
    .unwrap();
    let kind_check: (bool, String) = sqlx::query_as(
        "SELECT convalidated, pg_get_constraintdef(oid) FROM pg_constraint \
         WHERE conrelid = 'catalog.documents'::regclass AND conname = 'documents_kind_check'",
    )
    .fetch_one(&store)
    .await
    .unwrap();

    assert_eq!(
        tables,
        [
            "attachment_blobs",
            "attachment_purge_receipts",
            "attachment_purged_digests",
            "attachment_text",
            "attachment_uploads"
        ]
    );
    let column = |table: &str, name: &str, kind: &str, nullable: &str| {
        (
            table.to_string(),
            name.to_string(),
            kind.to_string(),
            nullable.to_string(),
        )
    };
    assert_eq!(
        columns,
        [
            column(
                "catalog_state",
                "attachments_ready_at",
                "timestamp with time zone",
                "YES"
            ),
            column("changeset_entries", "attachment_manifest", "boolean", "NO"),
            column("revisions", "attachment_manifest", "boolean", "NO"),
        ]
    );
    // 0012 adds the check NOT VALID, 0015 validates it.
    assert!(kind_check.0, "documents_kind_check is validated");
    assert!(kind_check.1.contains("'attachment'"), "{}", kind_check.1);
}

/// The foreign keys of `attachment_uploads` each have an index, so deleting
/// a catalog (cascade) or a changeset (SET NULL) does not scan the table.
#[tokio::test(flavor = "multi_thread")]
async fn the_upload_foreign_keys_are_indexed() {
    let db = test_db().await;
    let store = store_pool(&db.pool);

    let indexes: Vec<(String, String)> = sqlx::query_as(
        "SELECT indexname::text, indexdef::text FROM pg_indexes \
         WHERE schemaname = 'catalog' AND tablename = 'attachment_uploads' \
           AND indexname IN ('attachment_uploads_catalog', 'attachment_uploads_changeset') \
         ORDER BY 1",
    )
    .fetch_all(&store)
    .await
    .unwrap();
    let fkey: String = sqlx::query_scalar(
        "SELECT pg_get_constraintdef(oid) FROM pg_constraint \
         WHERE conname = 'attachment_uploads_changeset_id_fkey'",
    )
    .fetch_one(&store)
    .await
    .unwrap();

    assert_eq!(indexes.len(), 2, "{indexes:?}");
    assert!(indexes[0].1.contains("(catalog_id)"), "{indexes:?}");
    assert!(indexes[1].1.contains("(changeset_id)"), "{indexes:?}");
    assert!(
        indexes[1].1.contains("WHERE (changeset_id IS NOT NULL)"),
        "{indexes:?}"
    );
    assert!(fkey.contains("ON DELETE SET NULL"), "{fkey}");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_blob_text_and_upload_tables_enforce_their_shape() {
    let db = test_db().await;
    let store = store_pool(&db.pool);
    let id = catalog(&db.pool, "shapes").await;
    let blob = |digest: Vec<u8>, size: i64| {
        sqlx::query(
            "INSERT INTO catalog.attachment_blobs (catalog_id, sha256, size, created_at, \
                 incarnation) VALUES ($1, $2, $3, now(), gen_random_uuid())",
        )
        .bind(id)
        .bind(digest)
        .bind(size)
    };

    let good = blob(vec![7; 32], 10).execute(&store).await;
    let short_digest = blob(vec![7; 31], 10).execute(&store).await;
    let negative = blob(vec![8; 32], -1).execute(&store).await;
    // Text needs its blob; the generated column is searchable.
    let orphan_text = sqlx::query(
        "INSERT INTO catalog.attachment_text (catalog_id, sha256, text) VALUES ($1, $2, 'x')",
    )
    .bind(id)
    .bind(vec![9u8; 32])
    .execute(&store)
    .await;
    sqlx::query(
        "INSERT INTO catalog.attachment_text (catalog_id, sha256, text) \
         VALUES ($1, $2, 'zebra crossing')",
    )
    .bind(id)
    .bind(vec![7u8; 32])
    .execute(&store)
    .await
    .unwrap();
    let matches: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM catalog.attachment_text \
         WHERE tsv @@ plainto_tsquery('simple', 'zebra')",
    )
    .fetch_one(&store)
    .await
    .unwrap();

    assert!(good.is_ok());
    assert!(short_digest.is_err());
    assert!(negative.is_err());
    assert!(orphan_text.is_err());
    assert_eq!(matches, 1);
}

/// A catalog that holds `.files/` content before 0009 to 0016 stays untouched and not
/// ready after it (decision P9): the migration reads no path.
#[tokio::test(flavor = "multi_thread")]
async fn existing_catalogs_are_not_ready_after_migration() {
    // Arrange: a bare database with the catalog schema as of 0008, holding a
    // catalog with an ordinary file under a `.files/` folder, a revision of it
    // and an open changeset entry for it.
    let db = crate::db::pg_support::TestDb::start().await;
    sqlx::query("CREATE SCHEMA catalog")
        .execute(&db.pool)
        .await
        .unwrap();
    CATALOG_MIGRATOR.run_to(8, &db.pool).await.unwrap();
    sqlx::raw_sql(
        "INSERT INTO catalog.catalog_state (id) VALUES (1);
         INSERT INTO catalog.documents (catalog_id, path, content, executable, revision, \
                                        updated_at, updated_by) \
             VALUES (1, 'example.files/notes.txt', 'hello', false, 1, now(), 'legacy');
         INSERT INTO catalog.revisions (catalog_id, path, revision, op, content, executable, \
                                        actor, message, created_at) \
             VALUES (1, 'example.files/notes.txt', 1, 'create', 'hello', false, 'legacy', '', now());
         INSERT INTO catalog.changesets (catalog_id, actor, state, created_at, updated_at) \
             VALUES (1, 'legacy', 'open', now(), now());
         INSERT INTO catalog.changeset_entries (changeset_id, path, content) \
             SELECT id, 'example.files/more.txt', 'more' FROM catalog.changesets;",
    )
    .execute(&db.pool)
    .await
    .unwrap();

    // Act
    CATALOG_MIGRATOR.run(&db.pool).await.unwrap();

    // Assert: not ready, and nothing is marked as a manifest or reclassified.
    let ready: Option<DateTime<Utc>> =
        sqlx::query_scalar("SELECT attachments_ready_at FROM catalog.catalog_state WHERE id = 1")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(ready, None);
    let flags: (bool, bool) = sqlx::query_as(
        "SELECT (SELECT attachment_manifest FROM catalog.revisions), \
                (SELECT attachment_manifest FROM catalog.changeset_entries)",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(flags, (false, false));
    assert_eq!(
        stored_kind(&db.pool, 1, "example.files/notes.txt").await,
        None
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_catalog_is_not_ready_and_a_document_can_be_an_attachment() {
    let db = test_db().await;
    let store = store_pool(&db.pool);
    let id = catalog(&db.pool, "fresh").await;

    let ready: Option<DateTime<Utc>> =
        sqlx::query_scalar("SELECT attachments_ready_at FROM catalog.catalog_state WHERE id = $1")
            .bind(id)
            .fetch_one(&store)
            .await
            .unwrap();
    write(
        &store,
        id,
        "notes/topic.files/a.txt",
        &Derived::of_path("notes/topic.files/a.txt", None, true),
    )
    .await;
    let bogus = sqlx::query("UPDATE catalog.documents SET kind = 'bogus' WHERE catalog_id = $1")
        .bind(id)
        .execute(&store)
        .await;

    assert_eq!(ready, None);
    assert_eq!(
        stored_kind(&store, id, "notes/topic.files/a.txt")
            .await
            .as_deref(),
        Some("attachment")
    );
    assert!(bogus.is_err(), "the kind check still refuses other kinds");
}

#[test]
fn an_attachment_path_is_derived_as_attachment() {
    let ready = Derived::of_path("notes/topic.files/a.txt", None, true);

    assert_eq!(
        ready,
        Derived {
            kind: Some("attachment"),
            ..Derived::default()
        }
    );
    assert_eq!(
        DocKind::attachment("notes/topic.files/a.txt", true),
        Some(DocKind::Attachment)
    );
}

#[test]
fn classification_follows_attachments_ready_at() {
    let path = "notes/topic.files/a.txt";

    // The same path: an attachment with the column set, an ordinary file
    // (no kind, as before) without it.
    assert_eq!(DocKind::attachment(path, true), Some(DocKind::Attachment));
    assert_eq!(DocKind::attachment(path, false), None);
    assert_eq!(Derived::of_path(path, None, true).kind, Some("attachment"));
    assert_eq!(Derived::of_path(path, None, false), Derived::default());
    // A path no attachment can have stays ordinary in a ready catalog:
    // `AttachmentPath::parse` is stricter than "the folder ends in `.files`".
    for ordinary in [
        "notes/topic.files/sub/a.txt",
        "topic.files/b.md",
        "index.files/x",
        "notes/topic.md",
        "AGENTS.md",
    ] {
        assert_eq!(DocKind::attachment(ordinary, true), None, "{ordinary}");
    }
}

#[test]
fn with_attachments_never_enabled_no_path_is_classified() {
    // No catalog is ready on a server that never enabled attachments, so no
    // path of any shape is classified.
    for path in [
        "example.files/notes.txt",
        "example.files/inner.md",
        "a/b.files/c.png",
        "b.files/x.purged.json",
        "index.md",
        "a/b.md",
    ] {
        assert_eq!(DocKind::attachment(path, false), None, "{path}");
        assert_eq!(
            Derived::of_path(path, None, false),
            Derived::of(None),
            "{path}"
        );
    }
}

/// The purge receipts' foreign key to the catalog is indexed (issue #1514):
/// the cascade of a catalog deletion finds its receipts by `catalog_id`, which
/// the primary key `(purge_id, catalog_id)` cannot serve. With sequential
/// scans off, the planner uses the index for that lookup.
#[tokio::test(flavor = "multi_thread")]
async fn the_purge_receipts_are_found_by_catalog_through_an_index() {
    let db = test_db().await;
    let store = store_pool(&db.pool);

    let mut tx = store.begin().await.unwrap();
    sqlx::query("SET LOCAL enable_seqscan = off")
        .execute(&mut *tx)
        .await
        .unwrap();
    let plan: Vec<String> = sqlx::query_scalar(
        "EXPLAIN SELECT 1 FROM catalog.attachment_purge_receipts WHERE catalog_id = $1",
    )
    .bind(1_i64)
    .fetch_all(&mut *tx)
    .await
    .unwrap();
    tx.rollback().await.unwrap();
    let plan = plan.join("\n");

    assert!(plan.contains("attachment_purge_receipts_catalog"), "{plan}");

    // The index is on `catalog_id` alone, so the cascade lookup stays exact.
    let definition: String = sqlx::query_scalar(
        "SELECT indexdef::text FROM pg_indexes \
         WHERE schemaname = 'catalog' AND tablename = 'attachment_purge_receipts' \
           AND indexname = 'attachment_purge_receipts_catalog'",
    )
    .fetch_one(&store)
    .await
    .unwrap();
    assert!(definition.ends_with("(catalog_id)"), "{definition}");
}
