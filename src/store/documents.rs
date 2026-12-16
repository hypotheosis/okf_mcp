//! Document rows: the columns derived from content, a catalog's published
//! documents, and the writers import and publish share.

use std::collections::HashSet;

use chrono::{DateTime, Utc};
use sqlx::PgExecutor;

use crate::error::OkfError;
use crate::okf::analysis::lint::CommitTimes;
use crate::okf::snapshot::{DocKind, SnapshotDoc};
use crate::okf::workspace::StoredFile;
use crate::okf::yaml::Value;

/// A live (published, not deleted) document.
// `derive(sqlx::FromRow)` maps a result row's columns onto the fields by name.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct DocumentRow {
    /// Catalog-relative path.
    pub path: String,
    /// The exact bytes.
    pub content: Vec<u8>,
    /// The execute bit.
    pub executable: bool,
    /// Its current revision.
    pub revision: i32,
    /// When that revision was written (server clock).
    pub updated_at: DateTime<Utc>,
}

/// Every live document of a catalog, by path.
///
/// # Arguments
/// * `executor` - a pool, connection or transaction (`&mut *tx`).
/// * `catalog_id` - the catalog's id.
///
/// # Returns
/// The rows without tombstones, ordered by path.
///
/// # Errors
/// [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "documents.published", catalog_id = catalog_id))]
pub async fn published<'e>(
    executor: impl PgExecutor<'e>,
    catalog_id: i64,
) -> Result<Vec<DocumentRow>, OkfError> {
    let rows = sqlx::query_as::<_, DocumentRow>(
        "SELECT path, content, executable, revision, updated_at FROM documents \
         WHERE catalog_id = $1 AND deleted_at IS NULL ORDER BY path",
    )
    .bind(catalog_id)
    .fetch_all(executor)
    .await?;
    Ok(rows)
}

/// The first string after every string that starts with `prefix`, in byte
/// order: the exclusive upper end of the prefix's range.
///
/// # Arguments
/// * `prefix` - a non-empty prefix.
///
/// # Returns
/// `prefix` with its last character stepped to the next one (trailing
/// characters that cannot step are dropped first), or `None` when no string
/// sorts after the whole range.
#[cfg_attr(
    dylint_lib = "hyp_tracing",
    allow(uninstrumented_fn, reason = "pure string arithmetic")
)]
pub(crate) fn prefix_upper_bound(prefix: &str) -> Option<String> {
    let mut chars: Vec<char> = prefix.chars().collect();
    while let Some(last) = chars.pop() {
        // `char::from_u32` skips the surrogate gap; a character with no
        // successor is dropped and the one before it steps instead.
        let next = (u32::from(last) + 1..=u32::from(char::MAX)).find_map(char::from_u32);
        if let Some(next) = next {
            chars.push(next);
            return Some(chars.into_iter().collect());
        }
    }
    None
}

/// The live attachment manifests under a folder, read as a byte-order range
/// that `documents_live_path_bytes` (migration 0016) serves.
///
/// A snapshot never holds a manifest (it is JSON, not markdown), so the
/// attachment tools read them here. The caller parses each row; the `kind`
/// column is not consulted.
///
/// # Arguments
/// * `executor` - a pool, connection or transaction.
/// * `catalog_id` - the catalog's id.
/// * `folder` - a catalog-relative prefix, such as `a.files/`. A range, not
///   `LIKE`, so `%` and `_` in it are literal.
///
/// # Returns
/// `(path, content)` pairs without tombstones, ordered by path in byte order.
///
/// # Errors
/// [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "documents.attachments_under", catalog_id = catalog_id))]
pub async fn attachments_under<'e>(
    executor: impl PgExecutor<'e>,
    catalog_id: i64,
    folder: &str,
) -> Result<Vec<(String, Vec<u8>)>, OkfError> {
    let rows = match prefix_upper_bound(folder) {
        Some(upper) => {
            sqlx::query_as(ATTACHMENTS_UNDER_SQL)
                .bind(catalog_id)
                .bind(folder)
                .bind(upper)
                .fetch_all(executor)
                .await?
        }
        // No string sorts after the range (an empty or all-maximal prefix):
        // an open-ended range.
        None => {
            sqlx::query_as(ATTACHMENTS_FROM_SQL)
                .bind(catalog_id)
                .bind(folder)
                .fetch_all(executor)
                .await?
        }
    };
    Ok(rows)
}

/// [`attachments_under`]'s query: the range `[$2, $3)` in byte order. The
/// `COLLATE "C"` on the column matches `documents_live_path_bytes`.
pub(crate) const ATTACHMENTS_UNDER_SQL: &str = "SELECT path, content FROM catalog.documents \
     WHERE catalog_id = $1 AND deleted_at IS NULL \
     AND path COLLATE \"C\" >= $2 COLLATE \"C\" AND path COLLATE \"C\" < $3 COLLATE \"C\" \
     ORDER BY path COLLATE \"C\"";

/// [`ATTACHMENTS_UNDER_SQL`] without an upper end.
const ATTACHMENTS_FROM_SQL: &str = "SELECT path, content FROM catalog.documents \
     WHERE catalog_id = $1 AND deleted_at IS NULL AND path COLLATE \"C\" >= $2 COLLATE \"C\" \
     ORDER BY path COLLATE \"C\"";

/// One live document's bytes, by exact path (the primary key).
///
/// # Arguments
/// * `executor` - a pool, connection or transaction.
/// * `catalog_id` - the catalog's id.
/// * `path` - the catalog-relative path.
///
/// # Returns
/// The content, or `None` when no live document has that path.
///
/// # Errors
/// [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "documents.content_at", catalog_id = catalog_id))]
pub async fn live_content_at<'e>(
    executor: impl PgExecutor<'e>,
    catalog_id: i64,
    path: &str,
) -> Result<Option<Vec<u8>>, OkfError> {
    Ok(sqlx::query_scalar(
        "SELECT content FROM documents \
         WHERE catalog_id = $1 AND path = $2 AND deleted_at IS NULL",
    )
    .bind(catalog_id)
    .bind(path)
    .fetch_optional(executor)
    .await?)
}

/// Lint's commit times from stored documents: each live document's last
/// revision time stands in for its last git commit (design "Read tools").
///
/// After a first import every document's time is the import time, so
/// `generated-after-commit` flags only stamps later than that import.
///
/// # Arguments
/// * `rows` - the live documents, as [`published`] returns them.
///
/// # Returns
/// Times keyed by catalog-relative path (the stored paths already have the
/// spelling lint looks up); no dirty paths (M5 adds a session's changeset
/// paths).
#[tracing::instrument(level = "debug", skip_all)]
pub fn commit_times(rows: &[DocumentRow]) -> CommitTimes {
    let times = rows
        .iter()
        // `fixed_offset()` turns a UTC time into one with an explicit `+00:00`
        // offset, the type lint compares stamps with.
        .map(|row| (row.path.clone(), row.updated_at.fixed_offset()))
        .collect();
    CommitTimes::new(times, HashSet::new())
}

/// The columns derived from a document's content (design "Storage"),
/// recomputed on every write so they never disagree with it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Derived {
    /// `concept`, `index`, `log`, `machinery` or `attachment`; `None` for files the
    /// snapshot does not hold (non-markdown files, skipped directories).
    // `&'static str`: always one of five string literals, so no allocation.
    pub kind: Option<&'static str>,
    /// Frontmatter `type`, if a string.
    pub concept_type: Option<String>,
    /// The title (frontmatter `title`, else the first heading).
    pub title: Option<String>,
    /// Frontmatter `status`, if a string.
    pub status: Option<String>,
    /// Frontmatter `tags`: the string items of a list.
    pub tags: Vec<String>,
}

impl Derived {
    /// The derived columns of a snapshot document.
    ///
    /// # Arguments
    /// * `doc` - the document; `None` (a file the snapshot does not hold, such
    ///   as an image or a script) gives all-empty columns.
    ///
    /// # Returns
    /// The columns to store beside the content.
    #[tracing::instrument(level = "debug", skip_all)]
    pub fn of(doc: Option<&SnapshotDoc>) -> Self {
        // `let ... else` is an early return when the pattern does not match,
        // like `if doc is None: return Derived()`.
        let Some(doc) = doc else {
            return Self::default();
        };
        let data = doc.frontmatter().data();
        // A closure (Python lambda) reading a string-valued frontmatter key.
        let text = |key: &str| {
            data.and_then(|data| data.get(key))
                .and_then(Value::as_str)
                .map(str::to_string)
        };
        let tags = match data.and_then(|data| data.get("tags")) {
            Some(Value::Seq(items)) => items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect(),
            Some(Value::Null | Value::Str(_) | Value::Map(_)) | None => Vec::new(),
        };
        Self {
            kind: Some(kind_name(doc.kind())),
            concept_type: text("type"),
            title: doc.title().map(str::to_string),
            status: text("status"),
            tags,
        }
    }

    /// As [`Derived::of`], for a catalog whose readiness for attachments is
    /// known (plan decision P9).
    ///
    /// An attachment path in a ready catalog has kind `attachment` and no
    /// other column: a manifest is JSON, not markdown, so the snapshot never
    /// holds it. In a catalog that is not ready the result is exactly
    /// [`Derived::of`]'s, whatever the path looks like.
    ///
    /// # Arguments
    /// * `path` - the document's catalog-relative path.
    /// * `doc` - its snapshot document, if the snapshot holds one.
    /// * `attachments_ready` - whether the catalog's `attachments_ready_at` is set.
    ///
    /// # Returns
    /// The columns to store beside the content.
    #[tracing::instrument(level = "debug", skip_all)]
    pub fn of_path(path: &str, doc: Option<&SnapshotDoc>, attachments_ready: bool) -> Self {
        match DocKind::attachment(path, attachments_ready) {
            Some(kind) => Self {
                kind: Some(kind_name(kind)),
                ..Self::default()
            },
            None => Self::of(doc),
        }
    }
}

/// Which document one write touches, at which revision, by whom and when.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DocumentWrite<'a> {
    /// The catalog.
    pub catalog_id: i64,
    /// Catalog-relative path, as stored.
    pub path: &'a str,
    /// The new revision (the old one + 1, tombstones included; 1 for a new path).
    pub revision: i32,
    /// Recorded as `updated_by` and the revision's `actor`.
    pub actor: &'a str,
    /// Recorded as `updated_at` (and `deleted_at`) and the revision's `created_at`.
    pub now: DateTime<Utc>,
}

/// A revision's operation (the schema's `CHECK` list).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RevisionOp {
    /// A publish wrote a path that had no live document.
    Create,
    /// A publish changed a live document.
    Update,
    /// A publish or an import removed a live document.
    Delete,
    /// An import added or changed a document.
    Import,
}

impl RevisionOp {
    /// The spelling stored in `revisions.op`.
    ///
    /// # Returns
    /// `"create"`, `"update"`, `"delete"` or `"import"`.
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(
            uninstrumented_fn,
            reason = "trivial accessor or conversion: maps a value, no I/O"
        )
    )]
    pub fn as_str(self) -> &'static str {
        match self {
            RevisionOp::Create => "create",
            RevisionOp::Update => "update",
            RevisionOp::Delete => "delete",
            RevisionOp::Import => "import",
        }
    }
}

/// What a `revisions` row records besides the document's identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RevisionRecord<'a> {
    /// The operation.
    pub op: RevisionOp,
    /// The content written (`None` for a delete: the row's content is NULL).
    pub file: Option<&'a StoredFile>,
    /// The changeset published (`None` for an import).
    pub changeset_id: Option<i64>,
    /// The publish message (`import` for an import).
    pub message: &'a str,
    /// The `users.id` of the person who published it, from the publishing
    /// credential; `None` for an import, a repair, a starter file or a
    /// credential no user owns. Stored without a foreign key: deleting the
    /// user leaves it.
    pub user_id: Option<&'a str>,
    /// Whether the content is a manifest written with attachment authority
    /// (plan decision P9): `revisions.attachment_manifest`, which `revert`'s
    /// history check reads. Publish copies it from the changeset's entry.
    pub attachment_manifest: bool,
}

impl<'a> RevisionRecord<'a> {
    /// An import's record: `import` with the content, or `delete` without.
    ///
    /// # Arguments
    /// * `file` - the imported file, or `None` for a file the import drops.
    ///
    /// # Returns
    /// The record, with the message `import` and no changeset.
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(
            uninstrumented_fn,
            reason = "trivial accessor or conversion: maps a value, no I/O"
        )
    )]
    pub fn import(file: Option<&'a StoredFile>) -> Self {
        Self {
            op: if file.is_some() {
                RevisionOp::Import
            } else {
                RevisionOp::Delete
            },
            file,
            changeset_id: None,
            message: "import",
            user_id: None,
            attachment_manifest: false,
        }
    }
}

/// Inserts or overwrites a document (reviving a tombstone), with its
/// derived columns.
///
/// # Arguments
/// * `conn` - the transaction's connection (pass `&mut tx`).
/// * `write` - path, revision, actor and time.
/// * `file` - the content and execute bit.
/// * `derived` - [`Derived::of`] the content's snapshot document.
///
/// # Errors
/// [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "documents.write_document"))]
pub async fn write_document<C>(
    conn: &mut C,
    write: &DocumentWrite<'_>,
    file: &StoredFile,
    derived: &Derived,
) -> Result<(), OkfError>
where
    C: Send,
    for<'c> &'c mut C: sqlx::PgExecutor<'c>,
{
    sqlx::query(
        "INSERT INTO documents (catalog_id, path, content, executable, revision, deleted_at, \
                                updated_at, updated_by, kind, concept_type, title, status, tags) \
         VALUES ($1, $2, $3, $4, $5, NULL, $6, $7, $8, $9, $10, $11, $12) \
         ON CONFLICT (catalog_id, path) DO UPDATE SET \
             content = EXCLUDED.content, executable = EXCLUDED.executable, \
             revision = EXCLUDED.revision, deleted_at = NULL, \
             updated_at = EXCLUDED.updated_at, updated_by = EXCLUDED.updated_by, \
             kind = EXCLUDED.kind, concept_type = EXCLUDED.concept_type, \
             title = EXCLUDED.title, status = EXCLUDED.status, tags = EXCLUDED.tags",
    )
    .bind(write.catalog_id)
    .bind(write.path)
    .bind(&file.content)
    .bind(file.executable)
    .bind(write.revision)
    .bind(write.now)
    .bind(write.actor)
    .bind(derived.kind)
    .bind(&derived.concept_type)
    .bind(&derived.title)
    .bind(&derived.status)
    .bind(&derived.tags)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Turns a live document into a tombstone (empty content, no derived columns).
///
/// # Arguments
/// * `conn` - the transaction's connection.
/// * `write` - path, revision, actor and time (also `deleted_at`).
///
/// # Errors
/// [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "documents.delete_document"))]
pub async fn delete_document<C>(conn: &mut C, write: &DocumentWrite<'_>) -> Result<(), OkfError>
where
    C: Send,
    for<'c> &'c mut C: sqlx::PgExecutor<'c>,
{
    sqlx::query(
        "UPDATE documents SET content = ''::bytea, executable = false, revision = $3, \
             deleted_at = $4, updated_at = $4, updated_by = $5, kind = NULL, \
             concept_type = NULL, title = NULL, status = NULL, tags = '{}' \
         WHERE catalog_id = $1 AND path = $2",
    )
    .bind(write.catalog_id)
    .bind(write.path)
    .bind(write.revision)
    .bind(write.now)
    .bind(write.actor)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Appends a history row, stamped with the generation the writer's
/// transaction is about to raise the catalog to (issue #1676): the stored
/// generation plus one. Every writer holds the catalog's lock and bumps the
/// generation in the same transaction, after its last revision, so the
/// stamp is the generation the revision is published in. A catalog with no
/// state row stamps nothing.
///
/// # Arguments
/// * `conn` - the transaction's connection.
/// * `write` - path, revision, actor and time.
/// * `record` - op, content, changeset, message and person.
///
/// # Errors
/// [`OkfError::Database`]: a unique violation if the revision already
/// exists (which the publish lock rules out; publish maps it to a conflict).
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "documents.record_revision"))]
pub async fn record_revision<C>(
    conn: &mut C,
    write: &DocumentWrite<'_>,
    record: &RevisionRecord<'_>,
) -> Result<(), OkfError>
where
    C: Send,
    for<'c> &'c mut C: sqlx::PgExecutor<'c>,
{
    sqlx::query(
        "INSERT INTO revisions (catalog_id, path, revision, op, content, executable, actor, \
                                changeset_id, message, created_at, user_id, attachment_manifest, \
                                generation) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, \
                 (SELECT generation + 1 FROM catalog_state WHERE id = $1))",
    )
    .bind(write.catalog_id)
    .bind(write.path)
    .bind(write.revision)
    .bind(record.op.as_str())
    .bind(record.file.map(|file| &file.content))
    .bind(record.file.is_some_and(|file| file.executable))
    .bind(write.actor)
    .bind(record.changeset_id)
    .bind(record.message)
    .bind(write.now)
    .bind(record.user_id)
    .bind(record.attachment_manifest)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// The spelling stored in `documents.kind` (the schema's `CHECK` list).
#[cfg_attr(
    dylint_lib = "hyp_tracing",
    allow(
        uninstrumented_fn,
        reason = "trivial accessor or conversion: maps a value, no I/O"
    )
)]
fn kind_name(kind: DocKind) -> &'static str {
    match kind {
        DocKind::Concept => "concept",
        DocKind::Index => "index",
        DocKind::Log => "log",
        DocKind::Machinery => "machinery",
        DocKind::Attachment => "attachment",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::test_db;
    use crate::okf::snapshot::Snapshot;
    use crate::okf::workspace::MemWorkspace;
    use crate::store::catalogs;
    use chrono::TimeZone;

    #[test]
    fn commit_times_are_the_documents_update_times() {
        let at = Utc.with_ymd_and_hms(2026, 11, 2, 12, 0, 0).unwrap();
        let rows = [DocumentRow {
            path: "a.md".to_string(),
            content: Vec::new(),
            executable: false,
            revision: 1,
            updated_at: at,
        }];

        let times = commit_times(&rows);

        let expected = CommitTimes::new(
            [("a.md".to_string(), at.fixed_offset())]
                .into_iter()
                .collect(),
            HashSet::new(),
        );
        assert_eq!(times, expected);
    }

    #[test]
    fn derived_columns_come_from_the_frontmatter() {
        let snapshot = Snapshot::build(&MemWorkspace::from_files([
            (
                "infra/time.md",
                "---\ntype: System\ntitle: Time server\nstatus: draft\ntags: [ntp, gps]\n---\n\
                 Body\n",
            ),
            ("infra/index.md", "# Infra\n"),
            ("log.md", "# Log\n"),
            ("AGENTS.md", "# Agents\n"),
        ]))
        .unwrap();

        let concept = Derived::of(snapshot.get("infra/time.md"));

        assert_eq!(
            concept,
            Derived {
                kind: Some("concept"),
                concept_type: Some("System".to_string()),
                title: Some("Time server".to_string()),
                status: Some("draft".to_string()),
                tags: vec!["ntp".to_string(), "gps".to_string()],
            }
        );
        assert_eq!(
            Derived::of(snapshot.get("infra/index.md")).kind,
            Some("index")
        );
        assert_eq!(Derived::of(snapshot.get("log.md")).kind, Some("log"));
        assert_eq!(
            Derived::of(snapshot.get("AGENTS.md")).kind,
            Some("machinery")
        );
        assert_eq!(Derived::of(None), Derived::default());
    }

    #[test]
    fn an_import_record_is_import_or_delete_with_the_message_import() {
        let file = StoredFile {
            content: b"x".to_vec(),
            executable: false,
        };

        let added = RevisionRecord::import(Some(&file));
        let dropped = RevisionRecord::import(None);

        assert_eq!(
            (added.op.as_str(), added.message, added.changeset_id),
            ("import", "import", None)
        );
        assert_eq!(dropped.op, RevisionOp::Delete);
        assert_eq!(dropped.file, None);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn published_lists_live_documents_by_path() {
        let db = test_db().await;
        let at = Utc.with_ymd_and_hms(2026, 11, 2, 12, 0, 0).unwrap();
        let catalog = catalogs::create(
            &db.pool,
            &crate::store::catalogs::NewCatalog {
                name: "pg",
                display_name: &crate::labels::DisplayName::default(),
                description: "",
                owner_team: crate::db::TEST_TEAM,
            },
            &crate::store::audit::AuditActor::cli(),
            at,
        )
        .await
        .unwrap();
        let other = catalogs::create(
            &db.pool,
            &crate::store::catalogs::NewCatalog {
                name: "other",
                display_name: &crate::labels::DisplayName::default(),
                description: "",
                owner_team: crate::db::TEST_TEAM,
            },
            &crate::store::audit::AuditActor::cli(),
            at,
        )
        .await
        .unwrap();
        for (catalog_id, path, deleted) in [
            (catalog.id, "b.md", false),
            (catalog.id, "a.md", false),
            (catalog.id, "gone.md", true),
            (other.id, "c.md", false),
        ] {
            sqlx::query(
                "INSERT INTO catalog.documents (catalog_id, path, content, executable, revision, \
                                        deleted_at, updated_at, updated_by) \
                 VALUES ($1, $2, $3, false, 1, $4, $5, 'test')",
            )
            .bind(catalog_id)
            .bind(path)
            .bind(path.as_bytes())
            .bind(deleted.then_some(at))
            .bind(at)
            .execute(&crate::db::store_pool(&db.pool))
            .await
            .unwrap();
        }

        let rows = published(&db.store(), catalog.id).await.unwrap();

        let paths: Vec<&str> = rows.iter().map(|row| row.path.as_str()).collect();
        // index.md and log.md are the catalog's starter files.
        assert_eq!(paths, ["a.md", "b.md", "index.md", "log.md"]);
        assert_eq!(
            rows[0],
            DocumentRow {
                path: "a.md".to_string(),
                content: b"a.md".to_vec(),
                executable: false,
                revision: 1,
                updated_at: at,
            }
        );
    }
}
