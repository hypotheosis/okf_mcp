//! What the download path shares (plan Task 10): the `get_attachment` tool and
//! `GET /attachments/download/{token}` build the same `Content-Disposition`
//! and read the same blob row, so the two cannot drift apart.

use percent_encoding::{utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
use uuid::Uuid;

use crate::attachments::manifest::{AttachmentName, AttachmentPath, Digest};
use crate::error::OkfError;
use crate::stores::CatalogDb;

/// The bytes of a filename that stay literal in a `filename*` value (RFC
/// 8187's `attr-char`, narrowed to letters, digits and `-._~`). Everything
/// else, a space, a quote, `;` and every non-ASCII byte included, is
/// percent-encoded, so a name cannot end the header's parameter or add one.
// `NON_ALPHANUMERIC` is the set of every non-alphanumeric byte; `remove`
// takes one out of it. Both are `const`, so this is built at compile time.
const FILENAME_LITERAL: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

/// The `Content-Disposition` of a download: always `attachment`, so a browser
/// saves the file instead of rendering it, with the name RFC 6266 style.
///
/// # Arguments
/// * `name` - the attachment's validated filename.
///
/// # Returns
/// `attachment; filename*=UTF-8''<percent-encoded name>`.
#[tracing::instrument(level = "trace", skip_all)]
pub fn content_disposition(name: &AttachmentName) -> String {
    format!(
        "attachment; filename*=UTF-8''{}",
        utf8_percent_encode(name.as_str(), FILENAME_LITERAL)
    )
}

/// A blob row: what a download checks before it touches the bucket.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Blob {
    /// The row's incarnation: a manifest or a token that names another one
    /// was minted before a purge and must not serve these bytes.
    pub incarnation: Uuid,
    /// The bytes' length.
    pub size: u64,
}

/// The catalog's blob row for `digest`, if the bytes were not purged.
///
/// # Arguments
/// * `db` - the catalog's store.
/// * `catalog_id` - the catalog.
/// * `digest` - the bytes' SHA-256.
///
/// # Returns
/// The row, or `None` when there is none (a purge deletes it).
///
/// # Errors
/// [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "attachments.blob", catalog_id = catalog_id))]
pub async fn blob(
    db: &CatalogDb,
    catalog_id: i64,
    digest: &Digest,
) -> Result<Option<Blob>, OkfError> {
    let row: Option<(Uuid, i64)> = sqlx::query_as(
        "SELECT incarnation, size FROM attachment_blobs WHERE catalog_id = $1 AND sha256 = $2",
    )
    .bind(catalog_id)
    .bind(digest.as_bytes().as_slice())
    .fetch_optional(db.executor())
    .await?;
    Ok(row.map(|(incarnation, size)| Blob {
        incarnation,
        // The column is checked `>= 0`; a bad value reads as empty, never panics.
        size: u64::try_from(size).unwrap_or(0),
    }))
}

/// The text ingest captured for `digest`, if it captured any.
///
/// # Arguments
/// * `db` - the catalog's store.
/// * `catalog_id` - the catalog.
/// * `digest` - the bytes' SHA-256.
///
/// # Returns
/// The text, or `None` for a binary file, one over `text_capture_max`, or a
/// purged one.
///
/// # Errors
/// [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "attachments.captured_text", catalog_id = catalog_id))]
pub async fn captured_text(
    db: &CatalogDb,
    catalog_id: i64,
    digest: &Digest,
) -> Result<Option<String>, OkfError> {
    let text: Option<String> = sqlx::query_scalar(
        "SELECT text FROM attachment_text WHERE catalog_id = $1 AND sha256 = $2",
    )
    .bind(catalog_id)
    .bind(digest.as_bytes().as_slice())
    .fetch_optional(db.executor())
    .await?;
    Ok(text)
}

/// The manifests under `folder`, as one reader sees them: the published ones,
/// with the pinned changeset's staged entries laid over them (a staged entry
/// replaces the published one, a staged deletion removes it).
///
/// A snapshot never holds a manifest, so this reads the stores directly.
///
/// # Arguments
/// * `db` - the catalog's store.
/// * `catalog_id` - the catalog.
/// * `changeset_id` - the changeset whose entries to lay over, if any.
/// * `folder` - a catalog-relative prefix, such as `a.files/`.
///
/// # Returns
/// `(path, manifest bytes)` pairs ordered by path.
///
/// # Errors
/// [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all)]
pub async fn manifests_under(
    db: &CatalogDb,
    catalog_id: i64,
    changeset_id: Option<i64>,
    folder: &str,
) -> Result<Vec<(String, Vec<u8>)>, OkfError> {
    let mut found: std::collections::BTreeMap<String, Vec<u8>> =
        crate::store::documents::attachments_under(db.executor(), catalog_id, folder)
            .await?
            .into_iter()
            .collect();
    if let Some(id) = changeset_id {
        for entry in crate::store::changesets::entries(db.executor(), id).await? {
            if !entry.path.starts_with(folder) || AttachmentPath::parse(&entry.path).is_none() {
                continue;
            }
            match entry.content {
                Some(content) => found.insert(entry.path, content),
                None => found.remove(&entry.path),
            };
        }
    }
    Ok(found.into_iter().collect())
}

/// One manifest's bytes, as [`manifests_under`] sees it, read by exact path.
///
/// # Arguments
/// * `db` - the catalog's store.
/// * `catalog_id` - the catalog.
/// * `changeset_id` - the changeset whose entries to lay over, if any.
/// * `path` - the attachment's catalog-relative path.
///
/// # Returns
/// The bytes, or `None` when no such attachment is live.
///
/// # Errors
/// [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all)]
pub async fn manifest_bytes(
    db: &CatalogDb,
    catalog_id: i64,
    changeset_id: Option<i64>,
    path: &str,
) -> Result<Option<Vec<u8>>, OkfError> {
    if let Some(id) = changeset_id {
        // The last staged entry for the path wins, as in `manifests_under`.
        let staged = crate::store::changesets::entries(db.executor(), id)
            .await?
            .into_iter()
            .rfind(|entry| entry.path == path && AttachmentPath::parse(path).is_some());
        if let Some(entry) = staged {
            return Ok(entry.content);
        }
    }
    crate::store::documents::live_content_at(db.executor(), catalog_id, path).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_disposition_is_always_an_attachment_and_encodes_the_name() {
        let plain = AttachmentName::new("notes-1.txt").unwrap();
        assert_eq!(
            content_disposition(&plain),
            "attachment; filename*=UTF-8''notes-1.txt"
        );
        // A quote, a semicolon, a space and a multibyte letter cannot escape the value.
        let hostile = AttachmentName::new("a\";b c\u{e9}.html").unwrap();
        assert_eq!(
            content_disposition(&hostile),
            "attachment; filename*=UTF-8''a%22%3Bb%20c%C3%A9.html"
        );
    }
}
