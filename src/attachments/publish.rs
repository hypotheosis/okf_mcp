//! The attachment checks a publish makes under the catalog lock (plan Task 9,
//! decisions P3, P5 and P6).
//!
//! [`revalidate`] runs before the entries are written. It re-reads every live
//! manifest against the catalog's `attachment_blobs` rows (a manifest staged
//! before a purge may name bytes that are gone, or bytes that were uploaded
//! again under a new incarnation), re-checks the quota against published
//! bytes plus the digests this publish adds, and marks those digests
//! published. [`check_owners`] runs on the merged result and refuses an
//! attachment whose concept is gone.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Utc};
use uuid::Uuid;

use crate::attachments::lock_digests;
use crate::attachments::manifest::{AttachmentPath, Digest, Manifest};
use crate::error::OkfError;
use crate::okf::analysis::Finding;
use crate::okf::workspace::MemWorkspace;
use crate::store::changesets::EntryRow;

/// The rule id of the warning a tombstoned manifest adds to the publish report.
const PURGED_RULE: &str = "attachment-purged";

/// What the store holds for one digest: the blob row's size, incarnation and
/// whether it is already published.
#[derive(Debug, Clone, Copy)]
struct BlobRow {
    size: i64,
    incarnation: Uuid,
    published: bool,
}

/// The attachment manifests among `entries`: the index of each entry whose
/// path is an attachment path with content, and what it holds.
///
/// # Errors
/// [`OkfError::Refused`] naming the path when such an entry is not a manifest
/// (the write path never stages one in a ready catalog).
#[tracing::instrument(level = "trace", skip_all)]
fn manifests_of(entries: &[EntryRow]) -> Result<Vec<(usize, Manifest)>, OkfError> {
    let mut manifests = Vec::new();
    for (index, entry) in entries.iter().enumerate() {
        let (Some(_), Some(content)) = (AttachmentPath::parse(&entry.path), &entry.content) else {
            continue;
        };
        let manifest = Manifest::from_bytes(content).map_err(|error| OkfError::Refused {
            reason: format!(
                "/{} is not a valid attachment manifest: {error}",
                entry.path
            ),
        })?;
        manifests.push((index, manifest));
    }
    Ok(manifests)
}

/// Re-validates the live manifests a publish is about to write, checks the
/// quota and marks the digests it adds as published (plan Task 9).
///
/// Runs inside the publish transaction, after the catalog's advisory lock,
/// which a purge also takes, so the two serialize. Takes the digest locks
/// (P6) of every digest it reads. A live manifest whose digest has no blob row,
/// or whose row has another incarnation, was purged after it was staged: its
/// entry is rewritten to the `Purged` tombstone and a warning is returned, so
/// the purge's intent survives and the publish still succeeds.
///
/// # Arguments
/// * `conn` - the publish's store transaction (`&mut tx`).
/// * `catalog_id` - the catalog.
/// * `quota` - the catalog's quota in bytes.
/// * `entries` - the merged entries; tombstoned manifests are rewritten in place.
/// * `now` - the publication time, set as `published_at`.
///
/// # Returns
/// A warning per tombstoned manifest.
///
/// # Errors
/// [`OkfError::AttachmentQuotaExceeded`] when published bytes plus the digests
/// this publish adds pass `quota` (nothing is marked); [`OkfError::Refused`]
/// for an attachment entry that is not a manifest; [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "attachments.revalidate", catalog_id = catalog_id))]
pub async fn revalidate<C>(
    conn: &mut C,
    catalog_id: i64,
    quota: u64,
    entries: &mut [EntryRow],
    now: DateTime<Utc>,
) -> Result<Vec<Finding>, OkfError>
where
    C: Send,
    for<'c> &'c mut C: sqlx::PgExecutor<'c>,
{
    let manifests = manifests_of(entries)?;
    let digests: Vec<Digest> = manifests
        .iter()
        .filter_map(|(_, manifest)| match manifest {
            Manifest::Live { sha256, .. } => Some(*sha256),
            Manifest::Purged { .. } => None,
        })
        .collect();
    if digests.is_empty() {
        return Ok(Vec::new());
    }
    lock_digests(&mut *conn, catalog_id, &digests).await?;
    let wanted: Vec<Vec<u8>> = digests
        .iter()
        .map(|digest| digest.as_bytes().to_vec())
        .collect();
    let rows: Vec<(Vec<u8>, i64, Uuid, bool)> = sqlx::query_as(
        "SELECT sha256, size, incarnation, published_at IS NOT NULL FROM attachment_blobs \
         WHERE catalog_id = $1 AND sha256 = ANY($2)",
    )
    .bind(catalog_id)
    .bind(&wanted)
    .fetch_all(&mut *conn)
    .await?;
    let blobs: BTreeMap<Vec<u8>, BlobRow> = rows
        .into_iter()
        .map(|(digest, size, incarnation, published)| {
            (
                digest,
                BlobRow {
                    size,
                    incarnation,
                    published,
                },
            )
        })
        .collect();

    let mut warnings = Vec::new();
    // Digests this publish makes published, with their sizes (deduplicated:
    // two manifests of the same bytes count once).
    let mut adding: BTreeMap<Vec<u8>, i64> = BTreeMap::new();
    for (index, manifest) in manifests {
        let Manifest::Live {
            sha256,
            incarnation,
            size,
            media_type,
            ..
        } = manifest
        else {
            continue;
        };
        let key = sha256.as_bytes().to_vec();
        match blobs.get(&key) {
            Some(blob) if blob.incarnation == incarnation => {
                if !blob.published {
                    adding.insert(key, blob.size);
                }
            }
            _ => {
                let tombstone = Manifest::Purged {
                    media_type,
                    purged: true,
                    sha256,
                    size,
                };
                let entry = &mut entries[index];
                entry.content = Some(tombstone.to_bytes()?);
                warnings.push(Finding {
                    file: entry.path.clone(),
                    line: 1,
                    rule: PURGED_RULE.to_string(),
                    message: "the bytes this manifest named were purged after it was staged; \
                              it is published as a purged tombstone"
                        .to_string(),
                });
            }
        }
    }
    if adding.is_empty() {
        return Ok(warnings);
    }
    let published: i64 = sqlx::query_scalar(
        "SELECT COALESCE(SUM(size), 0)::bigint FROM attachment_blobs \
         WHERE catalog_id = $1 AND published_at IS NOT NULL",
    )
    .bind(catalog_id)
    .fetch_one(&mut *conn)
    .await?;
    let used = u64::try_from(published).unwrap_or(0);
    let incoming: u64 = adding
        .values()
        .map(|size| u64::try_from(*size).unwrap_or(0))
        .fold(0_u64, u64::saturating_add);
    if used.saturating_add(incoming) > quota {
        return Err(OkfError::AttachmentQuotaExceeded { used, quota });
    }
    let adding: Vec<Vec<u8>> = adding.into_keys().collect();
    sqlx::query(
        "UPDATE attachment_blobs SET published_at = $3 \
         WHERE catalog_id = $1 AND sha256 = ANY($2) AND published_at IS NULL",
    )
    .bind(catalog_id)
    .bind(&adding)
    .bind(now)
    .execute(&mut *conn)
    .await?;
    Ok(warnings)
}

/// Refuses a publish that would leave an attachment without its concept
/// (plan decision P3), checked on the merged workspace.
///
/// Two changesets can each be valid alone and orphan an attachment together:
/// one stages an attachment while the other deletes or moves its concept. Both
/// the changed attachment paths and the attachments still under a changed
/// concept path are checked.
///
/// # Arguments
/// * `workspace` - the merged result the publish is about to write.
/// * `changed` - the paths this publish writes or deletes.
///
/// # Errors
/// [`OkfError::Refused`] naming each orphan and its missing concept.
#[tracing::instrument(level = "debug", skip_all)]
pub fn check_owners(workspace: &MemWorkspace, changed: &[String]) -> Result<(), OkfError> {
    let mut orphans: BTreeMap<String, String> = BTreeMap::new();
    let mut note = |attachment: AttachmentPath, path: &str| {
        let concept = attachment.concept().to_string();
        if workspace.stored(&concept).is_none() {
            orphans.insert(path.to_string(), concept);
        }
    };
    let mut directories: BTreeSet<String> = BTreeSet::new();
    for path in changed {
        if let Some(attachment) = AttachmentPath::parse(path) {
            if workspace.stored(path).is_some() {
                note(attachment, path);
            }
        } else if let Some(stem) = path.strip_suffix(".md") {
            directories.insert(format!("{stem}.files"));
        }
    }
    for directory in directories {
        for path in workspace.files_under(&directory) {
            if let Some(attachment) = AttachmentPath::parse(&path) {
                note(attachment, &path);
            }
        }
    }
    if orphans.is_empty() {
        return Ok(());
    }
    let listed: Vec<String> = orphans
        .iter()
        .map(|(path, concept)| format!("/{path} (its concept /{concept} does not exist)"))
        .collect();
    Err(OkfError::Refused {
        reason: format!(
            "this publish would leave attachments without their concept: {}. \
             Restore the concept or delete the attachments in the same changeset",
            listed.join(", ")
        ),
    })
}
