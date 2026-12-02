//! Fixtures for attachment tests, so a task can test its own rule before the
//! task that builds the real operation (plan Task 7). They write the rows
//! publish and ingest will write, directly, and use only the public API.
//!
//! The library's own tests include this file too (`#[path]` in
//! `src/write_attachment_tests.rs`, with `extern crate self as okf_mcp`), so
//! there is one copy.

#![allow(dead_code)]

use chrono::Utc;
use okf_mcp::attachments::manifest::{Digest, Manifest};
use sqlx::PgPool;

/// Publishes `manifest` at `path` as the next revision of that path, flagged
/// `attachment_manifest = true`, bypassing ingest: the document row (kind
/// `attachment`), its revision, and the catalog's `generation` bump so a
/// cached snapshot is refreshed. For a [`Manifest::Live`] it also inserts the
/// published `attachment_blobs` row carrying the manifest's incarnation (kept
/// if the row exists); no object is written.
///
/// # Arguments
/// * `pool` - the catalog's store pool (the `catalog` schema is qualified in
///   every statement).
/// * `catalog_id` - the catalog.
/// * `path` - the attachment path, catalog-relative.
/// * `manifest` - the manifest to store.
///
/// # Returns
/// The revision number written.
///
/// # Panics
/// On a database error or an unserializable manifest: this is test setup.
pub async fn seed_manifest(pool: &PgPool, catalog_id: i64, path: &str, manifest: &Manifest) -> i32 {
    let bytes = manifest.to_bytes().expect("manifest bytes");
    let now = Utc::now();
    let mut tx = pool.begin().await.expect("begin");
    sqlx::query("SELECT id FROM catalog.catalog_state WHERE id = $1 FOR UPDATE")
        .bind(catalog_id)
        .fetch_one(&mut *tx)
        .await
        .expect("lock the catalog");
    let (previous, revision): (Option<i32>, i32) = sqlx::query_as(
        "SELECT max(revision), coalesce(max(revision), 0) + 1 FROM catalog.revisions \
         WHERE catalog_id = $1 AND path = $2",
    )
    .bind(catalog_id)
    .bind(path)
    .fetch_one(&mut *tx)
    .await
    .expect("next revision");
    sqlx::query(
        "INSERT INTO catalog.documents \
         (catalog_id, path, content, executable, revision, updated_at, updated_by, kind) \
         VALUES ($1, $2, $3, false, $4, $5, 'fixture', 'attachment') \
         ON CONFLICT (catalog_id, path) DO UPDATE SET content = EXCLUDED.content, \
         revision = EXCLUDED.revision, deleted_at = NULL, updated_at = EXCLUDED.updated_at, \
         kind = 'attachment'",
    )
    .bind(catalog_id)
    .bind(path)
    .bind(&bytes)
    .bind(revision)
    .bind(now)
    .execute(&mut *tx)
    .await
    .expect("document row");
    sqlx::query(
        "INSERT INTO catalog.revisions \
         (catalog_id, path, revision, op, content, executable, actor, message, created_at, \
          attachment_manifest) \
         VALUES ($1, $2, $3, $4, $5, false, 'fixture', 'seed', $6, true)",
    )
    .bind(catalog_id)
    .bind(path)
    .bind(revision)
    .bind(if previous.is_some() {
        "update"
    } else {
        "create"
    })
    .bind(&bytes)
    .bind(now)
    .execute(&mut *tx)
    .await
    .expect("revision row");
    if let Manifest::Live {
        incarnation,
        sha256,
        size,
        ..
    } = manifest
    {
        sqlx::query(
            "INSERT INTO catalog.attachment_blobs \
             (catalog_id, sha256, size, created_at, published_at, incarnation) \
             VALUES ($1, $2, $3, $4, $4, $5) ON CONFLICT (catalog_id, sha256) DO NOTHING",
        )
        .bind(catalog_id)
        .bind(sha256.as_bytes().as_slice())
        .bind(i64::try_from(*size).expect("size fits"))
        .bind(now)
        .bind(incarnation)
        .execute(&mut *tx)
        .await
        .expect("blob row");
    }
    sqlx::query("UPDATE catalog.catalog_state SET generation = generation + 1 WHERE id = $1")
        .bind(catalog_id)
        .execute(&mut *tx)
        .await
        .expect("bump the generation");
    tx.commit().await.expect("commit");
    revision
}

/// Deletes the catalog's `attachment_blobs` row for `digest` (its text goes
/// with it by cascade), as a purge does. It touches no manifest and no
/// object.
///
/// # Arguments
/// * `pool` - the catalog's store pool.
/// * `catalog_id` - the catalog.
/// * `digest` - the bytes' digest.
///
/// # Panics
/// On a database error: this is test setup.
pub async fn drop_blob(pool: &PgPool, catalog_id: i64, digest: &Digest) {
    sqlx::query("DELETE FROM catalog.attachment_blobs WHERE catalog_id = $1 AND sha256 = $2")
        .bind(catalog_id)
        .bind(digest.as_bytes().as_slice())
        .execute(pool)
        .await
        .expect("delete the blob row");
}
