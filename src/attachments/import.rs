//! Import with real bytes (plan Task 13): an archive's attachment entries
//! become blobs and manifests, and its tombstones become purged manifests.
//!
//! Import is untrusted input. This module checks every attachment path before
//! any byte is prepared, streams each spooled entry through the same
//! [`ingest::prepare`] an upload uses (so nothing is held whole in memory),
//! checks the quota twice (early, to save work; inside the import's
//! transaction under the catalog lock, as the guarantee), and hands
//! [`crate::store::import`] what it needs to write the manifests in its one
//! transaction.
//!
//! Attachment rules apply only to a catalog that is ready for attachments
//! (plan decision P9); a catalog that is not keeps today's rules for every
//! path, so an archive's `.files/` files stay ordinary files there.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use chrono::{DateTime, Utc};

use crate::app::App;
use crate::archive::{Files, SpooledArchive, SpooledFile};
use crate::attachments::ingest::{
    self, ensure_ready, BucketHandle, Finalized, Finalizing, Prepared, Source, Target,
};
use crate::attachments::manifest::{AttachmentPath, Manifest, TOMBSTONE_SUFFIX};
use crate::error::OkfError;
use crate::okf::paths::in_files_tree;
use crate::okf::workspace::StoredFile;
use crate::store::catalogs::{self, CatalogRow};
use crate::store::import::{import_with, ImportOptions, ImportReport, ImportScope};
use crate::stores::CatalogDb;

/// The user recorded as the uploader when the importing credential has no
/// user (the command line, a key that predates users).
const UNKNOWN_UPLOADER: &str = "import";

/// One manifest document the import writes, with its bytes.
#[derive(Debug)]
pub(crate) struct ManifestDoc {
    /// The attachment's catalog path.
    pub(crate) path: String,
    /// The manifest as a stored file.
    pub(crate) file: StoredFile,
}

/// A fault a test injects after the blobs are finalized.
#[cfg(test)]
pub(crate) type Fault = Box<dyn FnOnce() -> Result<(), OkfError> + Send>;

/// What an import does about attachments, decided before its transaction.
pub struct AttachmentImport {
    /// Whether the catalog was ready when the archive was classified. The
    /// transaction reads it again under its lock and refuses a mismatch
    /// (when the import touches a `.files/` path). `None` means the caller
    /// did not classify: the import then refuses to touch a `.files/` path
    /// of a ready catalog, whose attachment rules it cannot apply.
    pub ready: Option<bool>,
    /// The catalog's bucket, when there are live attachments.
    pub bucket: Option<BucketHandle>,
    /// Each live attachment's path and prepared bytes, in path order.
    pub live: Vec<(AttachmentPath, Prepared)>,
    /// Each purged attachment's path and tombstone manifest.
    pub tombstones: Vec<(AttachmentPath, Manifest)>,
    /// Recorded as every manifest's `uploaded_by`.
    pub uploaded_by: String,
    /// `[attachments] default_catalog_quota`, in bytes.
    pub default_quota: u64,
    /// Whether the archive itself holds a `.files/` path that the import will
    /// write, set by the import before it merges in a machinery import's
    /// retained documents (whose attachment manifests are not incoming writes).
    pub(crate) incoming_in_tree: bool,
    /// Runs inside the transaction after the blobs are finalized.
    #[cfg(test)]
    pub(crate) fault: Option<Fault>,
    /// Runs inside the transaction right after the readiness row is locked
    /// (a test holds the lock here).
    #[cfg(test)]
    pub(crate) after_lock: Option<Fault>,
}

// Written by hand: the test-only fault is a closure, which has no `Debug`.
impl std::fmt::Debug for AttachmentImport {
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(uninstrumented_fn, reason = "a Debug formatter")
    )]
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AttachmentImport")
            .field("ready", &self.ready)
            .field("live", &self.live.len())
            .field("tombstones", &self.tombstones.len())
            .finish_non_exhaustive()
    }
}

impl AttachmentImport {
    /// An import with no attachments, that assumed `ready`: every `.files/`
    /// file in it (if any) is ordinary content.
    ///
    /// # Arguments
    /// * `ready` - the readiness the archive was classified under.
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(uninstrumented_fn, reason = "one-line constructor")
    )]
    pub fn plain(ready: bool) -> Self {
        Self {
            ready: Some(ready),
            bucket: None,
            live: Vec::new(),
            tombstones: Vec::new(),
            uploaded_by: UNKNOWN_UPLOADER.to_string(),
            default_quota: 0,
            incoming_in_tree: false,
            #[cfg(test)]
            fault: None,
            #[cfg(test)]
            after_lock: None,
        }
    }

    /// An import that did not classify its archive (the library's plain
    /// [`crate::store::import::import`]): it writes no attachment, and
    /// refuses to touch a `.files/` path of a catalog that is ready.
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(uninstrumented_fn, reason = "one-line constructor")
    )]
    pub fn unchecked() -> Self {
        Self {
            ready: None,
            ..Self::plain(false)
        }
    }

    /// Whether the import carries any attachment.
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(uninstrumented_fn, reason = "one-line accessor")
    )]
    pub(crate) fn is_empty(&self) -> bool {
        self.live.is_empty() && self.tombstones.is_empty()
    }

    /// The transaction's half of the import: the readiness and owner checks,
    /// the quota under the catalog lock, then [`ingest::finalize`] and the
    /// manifests.
    ///
    /// Runs on the import's store transaction after the catalog lock
    /// (`catalogs::lock_by_name`), and takes `catalog_state` `FOR KEY SHARE`
    /// (which a readiness transition's `FOR UPDATE` conflicts with) before
    /// anything is written.
    ///
    /// # Arguments
    /// * `conn` - the store transaction.
    /// * `account` - the account transaction (the quota override is an account row).
    /// * `catalog_id` - the catalog.
    /// * `files` - the documents the catalog will hold, besides these.
    /// * `now` - the time of every row written.
    ///
    /// # Returns
    /// The catalog's readiness under the lock, and the manifest documents to write.
    ///
    /// # Errors
    /// [`OkfError::Refused`] when the catalog's attachment mode changed since
    /// the archive was classified, or the catalog is gone;
    /// [`OkfError::ImportRefused`] for an orphan; [`OkfError::AttachmentQuotaExceeded`];
    /// [`OkfError::AttachmentsUnavailable`]; [`OkfError::Database`].
    #[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "attachments.import.commit", catalog_id = catalog_id))]
    pub(crate) async fn commit<C>(
        &mut self,
        conn: &mut C,
        account: &mut sqlx::PgConnection,
        catalog_id: i64,
        files: &Files,
        now: DateTime<Utc>,
    ) -> Result<(bool, Vec<ManifestDoc>), OkfError>
    where
        C: Send,
        for<'c> &'c mut C: sqlx::PgExecutor<'c>,
    {
        let ready = read_ready_locked(&mut *conn, catalog_id).await?;
        #[cfg(test)]
        if let Some(hook) = self.after_lock.take() {
            hook()?;
        }
        let touches = !self.is_empty() || self.incoming_in_tree;
        match self.ready {
            Some(assumed) if touches && assumed != ready => return Err(mode_changed()),
            None if touches && ready => {
                return Err(OkfError::Refused {
                    reason: "this catalog is ready for attachments: import an archive that \
                             holds `.files/` paths through the import route or command"
                        .to_string(),
                })
            }
            Some(_) | None => {}
        }
        if self.is_empty() {
            return Ok((ready, Vec::new()));
        }
        let problems = orphans(
            files,
            self.live.iter().map(|(path, _)| path),
            &self.tombstones,
        );
        if !problems.is_empty() {
            return Err(OkfError::ImportRefused { problems });
        }
        let quota = ingest::catalog_quota(&mut *account, catalog_id, self.default_quota).await?;
        let prepared: Vec<Prepared> = self
            .live
            .iter()
            .map(|(_, prepared)| prepared.clone())
            .collect();
        check_distinct_quota(&mut *conn, catalog_id, quota, &prepared).await?;
        let finalized = match &self.bucket {
            Some(bucket) if !prepared.is_empty() => {
                let finalizing = Finalizing {
                    catalog_id,
                    bucket,
                    now,
                    published_at: Some(now),
                };
                ingest::finalize(&mut *conn, &finalizing, &prepared).await?
            }
            _ => Vec::new(),
        };
        #[cfg(test)]
        if let Some(fault) = self.fault.take() {
            fault()?;
        }
        let docs = self.manifests(&finalized)?;
        Ok((ready, docs))
    }

    /// The manifest documents: a live manifest per finalized file, carrying
    /// the incarnation `finalize` returned (an archive's manifests carry
    /// none, and import never trusts one), and the tombstones as parsed.
    ///
    /// # Arguments
    /// * `finalized` - one per live file, in order.
    ///
    /// # Errors
    /// [`OkfError::Refused`] if a manifest does not serialize.
    #[tracing::instrument(level = "trace", skip_all)]
    fn manifests(&self, finalized: &[Finalized]) -> Result<Vec<ManifestDoc>, OkfError> {
        let live = self
            .live
            .iter()
            .zip(finalized)
            .map(|((path, prepared), done)| {
                (
                    path,
                    Manifest::Live {
                        incarnation: done.incarnation,
                        media_type: prepared.media_type_sniffed.clone(),
                        sha256: done.sha256,
                        size: done.size,
                        uploaded_by: self.uploaded_by.clone(),
                    },
                )
            });
        let tombstones = self
            .tombstones
            .iter()
            .map(|(path, manifest)| (path, manifest.clone()));
        live.chain(tombstones)
            .map(|(path, manifest)| {
                Ok(ManifestDoc {
                    path: path.path(),
                    file: StoredFile {
                        content: manifest.to_bytes()?,
                        executable: false,
                    },
                })
            })
            .collect()
    }
}

/// The refusal for a catalog whose attachment mode changed during an import.
#[tracing::instrument(level = "trace", skip_all)]
fn mode_changed() -> OkfError {
    OkfError::Refused {
        reason: "the catalog's attachment mode changed during the import; run it again".to_string(),
    }
}

/// Reads `attachments_ready_at IS NOT NULL` with `catalog_state` locked `FOR
/// KEY SHARE`: a readiness transition (`FOR UPDATE`) waits for this
/// transaction, and one that committed first is seen here.
///
/// # Arguments
/// * `conn` - the store transaction.
/// * `catalog_id` - the catalog.
///
/// # Errors
/// [`OkfError::Refused`] when the catalog is gone; [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "attachments.import.read_ready", catalog_id = catalog_id))]
pub(crate) async fn read_ready_locked<C>(conn: &mut C, catalog_id: i64) -> Result<bool, OkfError>
where
    C: Send,
    for<'c> &'c mut C: sqlx::PgExecutor<'c>,
{
    let ready: Option<bool> = sqlx::query_scalar(
        "SELECT attachments_ready_at IS NOT NULL FROM catalog_state \
         WHERE id = $1 AND deleted_at IS NULL FOR KEY SHARE",
    )
    .bind(catalog_id)
    .fetch_optional(&mut *conn)
    .await?;
    ready.ok_or_else(|| OkfError::Refused {
        reason: crate::store::changesets::CATALOG_GONE.to_string(),
    })
}

/// Refuses imported attachments that would take the catalog past its quota:
/// the published bytes in `attachment_blobs` (a `--replace` import keeps old
/// revisions, whose blobs stay chargeable) plus each distinct digest not
/// already counted.
///
/// # Arguments
/// * `conn` - a store connection (the import's transaction, or the pool).
/// * `catalog_id` - the catalog.
/// * `quota` - the quota in bytes.
/// * `prepared` - the prepared files.
///
/// # Errors
/// [`OkfError::AttachmentQuotaExceeded`]; [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "attachments.import.check_quota", catalog_id = catalog_id))]
pub(crate) async fn check_distinct_quota<C>(
    conn: &mut C,
    catalog_id: i64,
    quota: u64,
    prepared: &[Prepared],
) -> Result<(), OkfError>
where
    C: Send,
    for<'c> &'c mut C: sqlx::PgExecutor<'c>,
{
    let used: i64 = sqlx::query_scalar(
        "SELECT COALESCE(SUM(size), 0)::bigint FROM attachment_blobs \
         WHERE catalog_id = $1 AND published_at IS NOT NULL",
    )
    .bind(catalog_id)
    .fetch_one(&mut *conn)
    .await?;
    let digests: Vec<Vec<u8>> = prepared
        .iter()
        .map(|file| file.sha256.as_bytes().to_vec())
        .collect();
    let counted: Vec<Vec<u8>> = sqlx::query_scalar(
        "SELECT sha256 FROM attachment_blobs \
         WHERE catalog_id = $1 AND published_at IS NOT NULL AND sha256 = ANY($2)",
    )
    .bind(catalog_id)
    .bind(&digests)
    .fetch_all(&mut *conn)
    .await?;
    let counted: HashSet<Vec<u8>> = counted.into_iter().collect();
    let mut seen = HashSet::new();
    let incoming: u64 = prepared
        .iter()
        .filter(|file| {
            let digest = file.sha256.as_bytes().to_vec();
            !counted.contains(&digest) && seen.insert(digest)
        })
        .map(|file| file.size)
        .fold(0, u64::saturating_add);
    let used = u64::try_from(used).unwrap_or(0);
    if used.saturating_add(incoming) > quota {
        return Err(OkfError::AttachmentQuotaExceeded { used, quota });
    }
    Ok(())
}

/// The problem lines for every attachment whose concept is not among `files`
/// (the documents the catalog will hold).
///
/// # Arguments
/// * `files` - the documents besides the attachments.
/// * `live` - the live attachments' paths.
/// * `tombstones` - the tombstones' paths and manifests.
///
/// # Returns
/// One line per orphan, in path order; empty when there is none.
#[tracing::instrument(level = "trace", skip_all)]
fn orphans<'a>(
    files: &Files,
    live: impl Iterator<Item = &'a AttachmentPath>,
    tombstones: &'a [(AttachmentPath, Manifest)],
) -> Vec<String> {
    let paths = live.chain(tombstones.iter().map(|(path, _)| path));
    let orphaned: BTreeSet<String> = paths
        .filter(|path| !files.contains_key(path.concept()))
        .map(|path| {
            format!(
                "{}: its concept {} is not in the catalog",
                path.path(),
                path.concept()
            )
        })
        .collect();
    orphaned.into_iter().collect()
}

/// An archive's attachments, checked and sorted: what [`classify`] returns.
#[derive(Debug, Default)]
struct Classified {
    /// The archive's other files.
    files: Files,
    /// The spooled entries, by their attachment paths.
    live: BTreeMap<String, (AttachmentPath, SpooledFile)>,
    /// The tombstones, by their attachment paths.
    tombstones: Vec<(AttachmentPath, Manifest)>,
}

/// Checks an archive's attachment paths against the attachment rules, before
/// any byte is prepared (plan Task 13): every file under a `.files/` folder
/// must be a valid attachment path, every `.purged.json` file under one a
/// tombstone of such a path with a purged manifest, and every owning concept
/// must be in the archive. Every problem is listed.
///
/// # Arguments
/// * `archive` - the archive as read, with attachment entries spooled.
///
/// # Returns
/// The archive split into documents, live attachments and tombstones.
///
/// # Errors
/// [`OkfError::ImportRefused`] listing every problem.
#[tracing::instrument(level = "debug", skip_all)]
fn classify(archive: SpooledArchive) -> Result<Classified, OkfError> {
    let SpooledArchive { files, attachments } = archive;
    let mut problems = Vec::new();
    let mut documents = Files::new();
    let mut tombstones = Vec::new();
    for (path, file) in files {
        if !in_files_tree(&path) {
            documents.insert(path, file);
            continue;
        }
        // Only a tombstone is read into memory under a `.files/` folder; any
        // other file there was spooled.
        let Some(stem) = path.strip_suffix(TOMBSTONE_SUFFIX) else {
            problems.push(format!("{path}: not an attachment path"));
            continue;
        };
        let Some(target) = AttachmentPath::parse(stem) else {
            problems.push(format!("{path}: not a valid attachment tombstone path"));
            continue;
        };
        match Manifest::from_bytes(&file.content) {
            Ok(manifest @ Manifest::Purged { .. }) => tombstones.push((target, manifest)),
            Ok(Manifest::Live { .. }) | Err(_) => {
                problems.push(format!("{path}: not a purged-attachment manifest"));
            }
        }
    }
    let mut live = BTreeMap::new();
    for (path, spooled) in attachments {
        match AttachmentPath::parse(&path) {
            Some(parsed) if parsed.path() == path => {
                live.insert(path, (parsed, spooled));
            }
            _ => problems.push(format!("{path}: not a valid attachment path")),
        }
    }
    for (target, _) in &tombstones {
        if live.contains_key(&target.path()) {
            problems.push(format!(
                "{}: present both as a file and as a purged tombstone",
                target.path()
            ));
        }
    }
    problems.extend(orphans(
        &documents,
        live.values().map(|(path, _)| path),
        &tombstones,
    ));
    problems.sort();
    if problems.is_empty() {
        Ok(Classified {
            files: documents,
            live,
            tombstones,
        })
    } else {
        Err(OkfError::ImportRefused { problems })
    }
}

/// Whether an archive holds anything that the attachment rules apply to: a
/// spooled entry, or a file under a `.files/` folder (a tombstone from a
/// tarball, any file from a directory source).
///
/// # Arguments
/// * `archive` - the archive as read.
#[tracing::instrument(level = "trace", skip_all)]
pub fn carries_attachments(archive: &SpooledArchive) -> bool {
    !archive.attachments.is_empty() || archive.files.keys().any(|path| in_files_tree(path))
}

/// Imports an archive read by [`crate::archive::read_tarball_spooled`],
/// with attachments: the entry point the import route and the command line
/// share.
///
/// Classifies the archive by the catalog's readiness (running the
/// transition first when the archive carries attachments and attachments are
/// enabled); in a ready catalog checks every attachment path, prepares each
/// spooled entry through [`ingest::prepare`] (no changeset), checks the quota
/// against the prepared sizes, then runs the import. After a commit it
/// removes the temporary copies; after a failure it leaves its intents for the
/// sweep, which finds any content object the transaction promoted.
///
/// # Arguments
/// * `app` - the server (for the bucket, the clock and the configuration).
/// * `db` - the catalog's store.
/// * `catalog` - the catalog's name.
/// * `archive` - the archive as read, attachment entries spooled.
/// * `options` - as for [`crate::store::import::import`].
///
/// # Returns
/// The import's report; attachments are in its `added`, `updated` and
/// `unchanged` like any document.
///
/// # Errors
/// As [`crate::store::import::import`]; [`OkfError::ImportRefused`] naming
/// every invalid attachment path or orphan, before any byte is prepared;
/// [`OkfError::Refused`] when the catalog cannot become ready or its mode
/// changed during the import; [`OkfError::AttachmentTooLarge`],
/// [`OkfError::SecretDetected`], [`OkfError::AttachmentQuotaExceeded`] and
/// [`OkfError::AttachmentsUnavailable`] from the files themselves.
#[tracing::instrument(level = "debug", skip_all)]
pub async fn import_archive(
    app: &App,
    db: &CatalogDb,
    catalog: &str,
    archive: SpooledArchive,
    options: &ImportOptions<'_>,
) -> Result<ImportReport, OkfError> {
    let row = catalogs::row_by_name(app.accounts().executor(), catalog).await?;
    let Some(row) = row else {
        // An unknown catalog: the import itself says so.
        return import_with(
            db,
            catalog,
            archive.into_files()?,
            &mut AttachmentImport::plain(false),
            options,
        )
        .await;
    };
    // Machinery imports ignore everything but machinery: no attachment is read.
    let archive = if options.scope == ImportScope::Machinery {
        // Live files and tombstones alike: a tombstone left in `files` would
        // be written over a live manifest.
        let mut files = archive.files;
        files.retain(|path, _| !in_files_tree(path));
        SpooledArchive {
            files,
            attachments: BTreeMap::new(),
        }
    } else {
        archive
    };
    let carries_attachments = carries_attachments(&archive);
    let mut ready = ready_now(db, row.id).await?;
    if !ready && carries_attachments && app.config().attachments.enabled {
        // The first attachment call in this catalog (plan decision P9).
        ensure_ready(app, &row).await?;
        ready = true;
    }
    if !ready || !carries_attachments {
        // Today's rules for every path, or no attachment to handle.
        return import_with(
            db,
            catalog,
            archive.into_files()?,
            &mut AttachmentImport::plain(ready),
            options,
        )
        .await;
    }
    let classified = classify(archive)?;
    let attach = prepare_all(app, &row, classified, options).await?;
    let (mut attach, files) = (attach.0, attach.1);
    attach.ready = Some(ready);
    let prepared: Vec<Prepared> = attach
        .live
        .iter()
        .map(|(_, prepared)| prepared.clone())
        .collect();
    let bucket = attach.bucket.clone();
    let result = import_with(db, catalog, files, &mut attach, options).await;
    if result.is_ok() {
        if let Some(bucket) = &bucket {
            ingest::cleanup_tmp(db, bucket, &prepared).await;
        }
    }
    result
}

/// Whether the catalog is ready, read without a lock (the import re-reads it
/// under its lock).
///
/// # Errors
/// [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "attachments.import.ready_now", catalog_id = catalog_id))]
async fn ready_now(db: &CatalogDb, catalog_id: i64) -> Result<bool, OkfError> {
    let ready: Option<bool> = sqlx::query_scalar(
        "SELECT attachments_ready_at IS NOT NULL FROM catalog_state WHERE id = $1",
    )
    .bind(catalog_id)
    .fetch_optional(db.executor())
    .await?;
    Ok(ready.unwrap_or(false))
}

/// Prepares every spooled attachment, one at a time, and checks the quota
/// against the prepared sizes. On a failure the temporary copies made so far
/// are removed (nothing is committed and no content object exists yet).
///
/// # Returns
/// The import's attachment half, and the archive's documents.
///
/// # Arguments
/// * `app`, `row` - the server and the catalog.
/// * `classified` - the checked archive.
/// * `options` - for the uploader.
///
/// # Errors
/// As [`ingest::prepare`] and [`check_distinct_quota`].
#[tracing::instrument(level = "debug", skip_all)]
async fn prepare_all(
    app: &App,
    row: &CatalogRow,
    classified: Classified,
    options: &ImportOptions<'_>,
) -> Result<(AttachmentImport, Files), OkfError> {
    let Classified {
        files,
        live,
        tombstones,
    } = classified;
    let bucket = if live.is_empty() {
        None
    } else {
        Some(BucketHandle::open(app, row).await?)
    };
    let db = app.store_db(&row.store).await?;
    let mut prepared_live = Vec::with_capacity(live.len());
    for (path, (target, spooled)) in live {
        let source = Source::File(spooled.file, spooled.len);
        // Boxed: these futures are large, and a test thread has a small stack.
        let prepared = Box::pin(ingest::prepare(
            app,
            row,
            source,
            &Target {
                changeset_id: None,
                path: &path,
            },
        ))
        .await;
        match prepared {
            Ok(prepared) => prepared_live.push((target, prepared)),
            Err(error) => {
                discard_all(&db, bucket.as_ref(), &prepared_live).await;
                return Err(error);
            }
        }
    }
    let quota = ingest::catalog_quota(
        app.accounts().executor(),
        row.id,
        app.config().attachments.default_catalog_quota.as_u64(),
    )
    .await;
    let early = match quota {
        Ok(quota) => {
            let prepared: Vec<Prepared> = prepared_live
                .iter()
                .map(|(_, prepared)| prepared.clone())
                .collect();
            let mut conn = db.acquire().await?;
            check_distinct_quota(&mut conn, row.id, quota, &prepared).await
        }
        Err(error) => Err(error),
    };
    if let Err(error) = early {
        discard_all(&db, bucket.as_ref(), &prepared_live).await;
        return Err(error);
    }
    Ok((
        AttachmentImport {
            ready: Some(true),
            bucket,
            live: prepared_live,
            tombstones,
            uploaded_by: options
                .audit
                .user_id
                .clone()
                .unwrap_or_else(|| UNKNOWN_UPLOADER.to_string()),
            default_quota: app.config().attachments.default_catalog_quota.as_u64(),
            incoming_in_tree: false,
            #[cfg(test)]
            fault: None,
            #[cfg(test)]
            after_lock: None,
        },
        files,
    ))
}

/// Removes the temporary copies of files prepared by an import that fails
/// before its transaction: no content object exists for them yet.
#[tracing::instrument(level = "debug", skip_all)]
async fn discard_all(
    db: &CatalogDb,
    bucket: Option<&BucketHandle>,
    prepared: &[(AttachmentPath, Prepared)],
) {
    if let Some(bucket) = bucket {
        let prepared: Vec<Prepared> = prepared.iter().map(|(_, file)| file.clone()).collect();
        ingest::cleanup_tmp(db, bucket, &prepared).await;
    }
}

/// Classifies and prepares an archive for a test that drives
/// [`import_with`] itself (to inject a fault, say), as [`import_archive`] does.
///
/// # Returns
/// The attachment half and the archive's documents.
///
/// # Errors
/// As [`classify`] and [`prepare_all`].
#[cfg(test)]
#[cfg_attr(
    dylint_lib = "hyp_tracing",
    allow(uninstrumented_fn, reason = "a test helper")
)]
pub(crate) async fn testing_prepare(
    app: &App,
    row: &CatalogRow,
    archive: SpooledArchive,
) -> Result<(AttachmentImport, Files), OkfError> {
    let classified = classify(archive)?;
    let options = ImportOptions {
        replace: true,
        scope: ImportScope::Everything,
        expect_generation: None,
        expect_catalog_id: None,
        actor: "test/import",
        audit: &crate::store::audit::AuditActor::cli(),
        now: chrono::Utc::now(),
    };
    prepare_all(app, row, classified, &options).await
}
