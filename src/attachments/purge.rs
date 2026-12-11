//! Owner purge (plan Task 14, decisions P4 and P6, spec Decision 22): removes
//! one digest's bytes from a catalog and turns every manifest that names it
//! into a tombstone, in one store transaction.
//!
//! [`purge_in_catalog`] is the reusable core: the owner tool
//! (`purge_attachment`) calls it with an owner check, and the admin purge of
//! Task 15 calls it without one. Its steps, in lock order (P6, "one lock order
//! for staging and purge"):
//!
//! 1. the in-process publish lock, then an account transaction that locks the
//!    people the audit entry names, checks the owner (when asked) and resolves
//!    the actor, as `publish` does;
//! 2. the store transaction: the catalog advisory lock, `catalog_state`
//!    `FOR KEY SHARE`, then the digest lock;
//! 3. the intents naming the digest are locked; every `documents`, `revisions`
//!    and open `changeset_entries` row whose manifest names the digest is
//!    rewritten to the [`Manifest::Purged`] tombstone; the `attachment_blobs`
//!    row (its text cascades) and the intent rows are deleted; the generation
//!    is bumped, the audit entry written and the invalidation queued;
//! 4. every version of the content object and of each intent's `tmp/{id}` is
//!    deleted **before** the commit, so a failed delete rolls everything back
//!    and the purge is simply run again (it is idempotent);
//! 5. both transactions commit, and this replica's state is refreshed.
//!
//! The purge never locks a `changesets` row, so it cannot wait on a stager
//! that holds one while waiting for the digest lock.
//!
//! **The purge boundary is the digest known at purge time.** An upload whose
//! intent already names the digest when the purge commits loses its intent and
//! fails at finalize; an upload still streaming has no digest yet, so its
//! intent is not selected and it becomes a new upload of those bytes.

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sqlx::PgConnection;
use uuid::Uuid;

use crate::app::App;
use crate::attachments::ingest::BucketHandle;
use crate::attachments::lock_digest;
use crate::attachments::manifest::{Digest, Manifest};
use crate::attachments::purge_hold;
use crate::attachments::store::ObjectKey;
use crate::attachments::sweep::delete_objects;
use crate::error::OkfError;
use crate::invalidate::{invalidate, Invalidation};
use crate::store::audit::{self, Action, AuditActor, CatalogEntry};
use crate::store::catalogs::{self, CatalogGeneration, CatalogRow};
use crate::store::changesets;
use crate::store::publish::lock_people;

/// How many paths the audit entry lists; the rest are counted. The entry is a
/// small JSON object, and a digest can name a path with a long history.
const AUDIT_PATHS: usize = 100;

/// How many paths a report lists; the rest are counted in `rewritten`.
pub const MAX_PATHS_LISTED: usize = 1000;

/// How many revisions a report lists per path; the rest are counted.
pub const MAX_REVISIONS_LISTED: usize = 100;

/// How many revisions per path the audit entry lists.
const AUDIT_REVISIONS: usize = 20;

/// How many manifest rows one batch of the rewrite loads: memory is bounded
/// by this, not by the length of a history.
const BATCH: i64 = 500;

/// How many characters of a reason the audit entry keeps.
const AUDIT_REASON_CHARS: usize = 500;

/// What a purge is asked, and who asks.
#[derive(Debug, Clone, Copy)]
pub struct PurgeArgs<'a> {
    /// Who purges, for the audit entry.
    pub actor: &'a AuditActor,
    /// Why (a legal reference, say); the admin purge requires one, the owner
    /// tool has none.
    pub reason: Option<&'a str>,
    /// `Some(users.id)` makes the purge an owner's: it is refused unless that
    /// user owns the catalog's owner team, checked under the membership lock
    /// held until the purge commits. `None` is the admin purge, which Task 15
    /// authorizes before it starts (the request's actor is checked as an
    /// admin user under lock).
    pub owner: Option<&'a str>,
    /// `Some(request id)` for a part of an admin purge (Task 15): the purge
    /// then writes a receipt in its store transaction, and a repeat of the
    /// same request in the same catalog finds the receipt and purges
    /// nothing. The owner purge passes `None`.
    pub receipt: Option<Uuid>,
}

/// One path a purge rewrote, with a bounded sample of its revisions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PurgedPath {
    /// The attachment's `/`-prefixed path.
    pub path: String,
    /// The first revision numbers of that path whose manifest became a
    /// tombstone, ascending, at most [`MAX_REVISIONS_LISTED`] of them (empty
    /// when only the current document or a staged entry named it).
    pub revisions: Vec<i32>,
    /// How many revisions of that path became tombstones, exactly.
    pub revision_count: u64,
}

/// What a purge removed from one catalog. Bounded however long a history is:
/// at most [`MAX_PATHS_LISTED`] paths with at most [`MAX_REVISIONS_LISTED`]
/// revisions each.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PurgeReport {
    /// The catalog's name.
    pub catalog: String,
    /// The first paths whose manifests were tombstoned, in path order. Empty
    /// when nothing named the digest any more (a repeat), or when only
    /// upload intents did.
    pub paths: Vec<PurgedPath>,
    /// How many distinct paths were tombstoned, exactly (`paths` may list
    /// fewer).
    pub path_count: u64,
    /// How many manifest rows (documents, revisions and staged entries) were
    /// rewritten in all, exactly.
    pub rewritten: u64,
    /// Whether more paths were rewritten than `paths` lists.
    pub truncated: bool,
}

/// Collects a purge's report in bounded memory: counts are exact, the lists
/// are capped.
#[derive(Debug, Default)]
struct Collector {
    /// The listed paths, keyed by their `/`-prefixed path.
    paths: BTreeMap<String, PurgedPath>,
    /// Distinct paths rewritten, counted in the database (`purge_paths`).
    path_count: u64,
    /// Manifest rows rewritten so far.
    rewritten: u64,
    /// Whether a path was left out of `paths` (set from the exact count).
    truncated: bool,
}

impl Collector {
    /// Records one rewritten manifest row of `path` (`revision` is `None` for
    /// a document or a staged entry).
    ///
    /// # Arguments
    /// * `path` - the attachment's path without the leading `/`.
    /// * `revision` - the revision number, for a history row.
    #[tracing::instrument(level = "trace", skip_all)]
    fn note(&mut self, path: &str, revision: Option<i32>) {
        self.rewritten += 1;
        let key = format!("/{path}");
        if !self.paths.contains_key(&key) && self.paths.len() >= MAX_PATHS_LISTED {
            return;
        }
        let listed = self.paths.entry(key.clone()).or_insert_with(|| PurgedPath {
            path: key,
            revisions: Vec::new(),
            revision_count: 0,
        });
        if let Some(revision) = revision {
            listed.revision_count += 1;
            // Revisions arrive ascending, so the sample is the first ones.
            if listed.revisions.len() < MAX_REVISIONS_LISTED {
                listed.revisions.push(revision);
            }
        }
    }

    /// The finished report.
    ///
    /// # Arguments
    /// * `catalog` - the catalog's name.
    #[tracing::instrument(level = "trace", skip_all)]
    fn into_report(self, catalog: &str) -> PurgeReport {
        PurgeReport {
            catalog: catalog.to_string(),
            paths: self.paths.into_values().collect(),
            path_count: self.path_count,
            rewritten: self.rewritten,
            truncated: self.truncated,
        }
    }
}

/// A test seam: the code under test announces on `reached` at its pause
/// point, then waits for `resume`. The purge pauses when it has inventoried
/// the intents (under its locks); `get_attachment_with` in `mcp::attachments`
/// after its blob check.
#[derive(Debug, Clone)]
pub(crate) struct Pause {
    /// Notified at the pause point.
    pub(crate) reached: std::sync::Arc<tokio::sync::Notify>,
    /// Waited on before the purge continues.
    pub(crate) resume: std::sync::Arc<tokio::sync::Notify>,
}

/// A purge that has committed: the report, and the generation to announce.
#[derive(Debug)]
pub(crate) struct Committed {
    /// What was purged.
    pub(crate) report: PurgeReport,
    /// The catalog's new generation when anything changed.
    pub(crate) change: Option<CatalogGeneration>,
}

/// Purges one digest from one catalog (the reusable core of the owner and
/// admin purges).
///
/// Idempotent: a repeat finds nothing to rewrite and reports no paths. A
/// failed object delete rolls the whole purge back and returns the error, so
/// re-running it finishes the job. A commit that fails after the delete leaves
/// live manifests whose bytes are gone (their downloads answer 404 with an
/// integrity log); re-running the purge completes it.
///
/// # Arguments
/// * `app` - the server.
/// * `catalog` - the catalog's registry row.
/// * `digest` - the bytes' SHA-256.
/// * `args` - who purges, why, and whether to check ownership.
///
/// # Returns
/// The catalog's name and the paths and revisions that became tombstones.
///
/// # Errors
/// [`OkfError::Forbidden`] when `args.owner` names a user who does not own the
/// catalog's owner team (checked before the purge opens its store transaction, so nothing is written);
/// [`OkfError::CatalogNotSelected`] when the catalog's state cannot be loaded;
/// [`OkfError::AttachmentsUnavailable`] when the bucket fails (nothing changes);
/// [`OkfError::StoreUnavailable`]; [`OkfError::Database`].
#[tracing::instrument(level = "info", name = "okf.attachments.purge", skip_all, fields(catalog_id = catalog.id))]
pub async fn purge_in_catalog(
    app: &App,
    catalog: &CatalogRow,
    digest: &Digest,
    args: &PurgeArgs<'_>,
) -> Result<PurgeReport, OkfError> {
    let state = app
        .listed_state(catalog)
        .await?
        .ok_or_else(|| OkfError::CatalogNotSelected {
            catalog: catalog.name.clone(),
        })?;
    // Held through the refresh, as `publish` holds it, so the next publish of
    // this catalog checks against this purge's result.
    let _purging = app.publish_lock(catalog.id).await;
    let before = state.current().generation();
    let committed = Box::pin(commit_purge(app, catalog, digest, args)).await?;
    // Committed, so another replica that reads now sees it: announce it.
    if let Some(change) = committed.change {
        app.announce_catalog(change);
    }
    // A crash or a failed refresh from here on is harmless: the generation
    // moved in the commit, so restarts and other replicas see the tombstones
    // and the next use of this state rebuilds it.
    if let Err(error) = state
        .refresh(&app.store_db(&catalog.store).await?, app.rebuild_locks())
        .await
    {
        tracing::warn!(
            kind = error.kind(),
            "refresh after purge failed; the next use retries"
        );
    }
    app.catalog_cache().refreshed_if_moved(&state, before).await;
    Ok(committed.report)
}

/// Steps 1 to 5 of the purge up to and including the commit, without the
/// refresh. Split from [`purge_in_catalog`] so a test can stop between the
/// commit and the local refresh.
///
/// # Arguments
/// * `app`, `catalog`, `digest`, `args` - as [`purge_in_catalog`].
///
/// # Returns
/// The report and, when anything changed, the generation to announce.
///
/// # Errors
/// As [`purge_in_catalog`].
#[tracing::instrument(level = "debug", skip_all, fields(catalog_id = catalog.id))]
pub(crate) async fn commit_purge(
    app: &App,
    catalog: &CatalogRow,
    digest: &Digest,
    args: &PurgeArgs<'_>,
) -> Result<Committed, OkfError> {
    commit_purge_with(app, catalog, digest, args, None).await
}

/// [`commit_purge`] with an optional [`Pause`] (the test seam) between
/// inventorying the intents and acting on them.
///
/// # Arguments
/// * `app`, `catalog`, `digest`, `args` - as [`purge_in_catalog`].
/// * `pause` - `None` in production.
///
/// # Returns
/// As [`commit_purge`].
///
/// # Errors
/// As [`purge_in_catalog`].
#[tracing::instrument(level = "debug", skip_all, fields(catalog_id = catalog.id))]
pub(crate) async fn commit_purge_with(
    app: &App,
    catalog: &CatalogRow,
    digest: &Digest,
    args: &PurgeArgs<'_>,
    pause: Option<&Pause>,
) -> Result<Committed, OkfError> {
    // Before any lock: a missing bucket row or an unreachable store refuses
    // the purge while nothing is held.
    let bucket = BucketHandle::open(app, catalog).await?;
    let db = app.store_db(&catalog.store).await?;
    let now = app.clock().now();
    // The account transaction wraps the store's: the audit entry's account ids
    // and the owner's membership lock come first (lock order: users, teams,
    // catalogs, then the store connection).
    let mut account_tx = app.accounts().begin().await?;
    lock_people(&mut account_tx, args.actor, &catalog.name).await?;
    if let Some(user_id) = args.owner {
        check_owner(&mut account_tx, catalog, user_id).await?;
    }
    let resolved = audit::resolve_actor(&mut account_tx, args.actor, catalog.id).await?;

    // Dropping `tx` without `commit()` (any `?` below) rolls everything back.
    let mut tx = db.begin().await?;
    catalogs::lock(&mut tx, catalog.id).await?;
    // A request that already has its receipt here is done: the catalog side
    // is idempotent by request id, so bytes attached again since stay live.
    // Nothing was written; dropping both transactions rolls them back.
    if let Some(request) = args.receipt {
        if let Some(report) = stored_receipt(&mut tx, request, catalog.id).await? {
            return Ok(Committed {
                report,
                change: None,
            });
        }
    }
    changesets::lock_catalog(&mut tx, catalog.id).await?;
    lock_digest(&mut tx, catalog.id, digest).await?;

    // The inventory is a transaction-local table, not a vector: a digest can
    // have many prepared or cleanup-pending intents, and the boundary ("the
    // intents that named the digest at purge time") must be fixed here, under
    // the row locks, and kept in the database. Nothing below re-queries by
    // digest, so an upload that records its digest later is never touched.
    sqlx::query("CREATE TEMP TABLE purge_intents (id uuid PRIMARY KEY) ON COMMIT DROP")
        .execute(&mut tx)
        .await?;
    let inventoried = sqlx::query(
        "WITH locked AS (SELECT id FROM attachment_uploads \
                         WHERE catalog_id = $1 AND sha256 = $2 FOR UPDATE) \
         INSERT INTO purge_intents SELECT id FROM locked",
    )
    .bind(catalog.id)
    .bind(digest.as_bytes().as_slice())
    .execute(&mut tx)
    .await?
    .rows_affected();

    if let Some(pause) = pause {
        pause.reached.notify_one();
        pause.resume.notified().await;
    }

    let collected = rewrite_manifests(&mut tx, catalog.id, digest).await?;
    // Only the intents inventoried above under their row locks: the rows are
    // chosen from the inventory, never re-selected by digest, because an upload still
    // streaming sets its digest without the digest lock, and READ COMMITTED
    // would show it to a second select (its `tmp/` object would then leak).
    let blob_rows = delete_rows(&mut tx, catalog.id, digest).await?;
    let report = collected.into_report(&catalog.name);

    // The receipt is written whether or not anything named the digest: the
    // request is then done for this catalog, and a repeat reports the same.
    if let Some(request) = args.receipt {
        write_receipt(&mut tx, request, catalog.id, &report, now).await?;
    }

    let mut change = None;
    if report.rewritten > 0 || blob_rows > 0 || inventoried > 0 {
        let generation = catalogs::bump_generation(&mut tx, catalog.id).await?;
        let entry = CatalogEntry {
            action: Action::CatalogAttachmentPurged,
            catalog_id: catalog.id,
            catalog: &catalog.name,
            details: audit_details(&report, digest, args.reason),
        };
        audit::record_catalog(&mut tx, &resolved, &entry, now).await?;
        invalidate(
            &mut tx,
            &[Invalidation::Catalog {
                id: catalog.id,
                generation,
            }],
        )
        .await?;
        change = Some(CatalogGeneration {
            catalog_id: catalog.id,
            generation,
        });
    }

    // The objects last, still under the digest lock: a failure here rolls the
    // rows back, and a concurrent upload of the same bytes (waiting on the
    // lock) then sees the object missing and re-copies from its own `tmp/`.
    delete_intent_objects(&mut tx, &bucket).await?;
    delete_objects(
        &bucket,
        &[ObjectKey::blob(&bucket.prefix, catalog.id, digest)],
    )
    .await?;

    // The hold starts from a reading taken here, after all the slow work and
    // right before the commit, not from `now` above. Until this transaction
    // commits, the blob row stays visible to `get_attachment`, which does not
    // take the digest lock. A download that saw the row may still sign its URL
    // after this commit, but it signs as of a clock reading taken before its
    // blob read (`download_url` in `mcp::attachments`), and that read saw the
    // row, so it began before this commit. Every URL therefore expires by the
    // commit instant plus `DOWNLOAD_LIFETIME`, however late it is signed.
    // Nothing unbounded sits between the reading here and the commit: the
    // record is one upsert of a row this transaction's digest lock protects
    // (see `purge_hold::record`), and the commit follows. The reading precedes
    // the commit by that and the commit's own latency only, which the hold's
    // skew margin (`PURGE_REUPLOAD_SKEW`) absorbs. Recorded whether or not
    // anything held the digest: a URL signed earlier may name it.
    purge_hold::record(&mut tx, catalog.id, digest, app.clock().now()).await?;
    tx.commit().await?;
    account_tx.commit().await?;
    Ok(Committed { report, change })
}

/// The report a request already stored for this catalog, if it has.
///
/// # Arguments
/// * `conn` - the purge's store transaction, after the catalog lock.
/// * `request` - the admin purge's request id.
/// * `catalog_id` - the catalog.
///
/// # Returns
/// The stored report, or `None` for a request not yet purged here.
///
/// # Errors
/// [`OkfError::Database`], or when the stored report does not parse.
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "purge.stored_receipt", catalog_id = catalog_id))]
pub(crate) async fn stored_receipt<C>(
    conn: &mut C,
    request: Uuid,
    catalog_id: i64,
) -> Result<Option<PurgeReport>, OkfError>
where
    C: Send,
    for<'c> &'c mut C: sqlx::PgExecutor<'c>,
{
    let stored: Option<serde_json::Value> = sqlx::query_scalar(
        "SELECT report FROM attachment_purge_receipts WHERE purge_id = $1 AND catalog_id = $2",
    )
    .bind(request)
    .bind(catalog_id)
    .fetch_optional(&mut *conn)
    .await?;
    stored
        .map(|value| {
            serde_json::from_value(value).map_err(|error| OkfError::Refused {
                reason: format!("a stored purge receipt does not parse: {error}"),
            })
        })
        .transpose()
}

/// Writes the receipt, in the purge's own transaction.
///
/// # Arguments
/// * `conn` - the purge's store transaction.
/// * `request` - the admin purge's request id.
/// * `catalog_id` - the catalog.
/// * `report` - the bounded report to keep.
/// * `now` - the server clock.
///
/// # Errors
/// [`OkfError::Database`] (a second writer of the same receipt cannot exist:
/// the catalog lock is held).
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "purge.write_receipt", catalog_id = catalog_id))]
async fn write_receipt<C>(
    conn: &mut C,
    request: Uuid,
    catalog_id: i64,
    report: &PurgeReport,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<(), OkfError>
where
    C: Send,
    for<'c> &'c mut C: sqlx::PgExecutor<'c>,
{
    let stored = serde_json::to_value(report).map_err(|error| OkfError::Refused {
        reason: format!("a purge report does not serialize: {error}"),
    })?;
    sqlx::query(
        "INSERT INTO attachment_purge_receipts (purge_id, catalog_id, report, created_at) \
         VALUES ($1, $2, $3, $4)",
    )
    .bind(request)
    .bind(catalog_id)
    .bind(stored)
    .bind(now)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Holds the user's owner membership of the catalog's owner team for the rest
/// of the account transaction, and checks the catalog still belongs to that
/// team.
///
/// # Arguments
/// * `conn` - the purge's account transaction, after the people are locked.
/// * `catalog` - the catalog.
/// * `user_id` - `users.id` of the would-be purger.
///
/// # Errors
/// [`OkfError::Forbidden`] when the user does not own the catalog's team (or
/// the catalog moved to another team meanwhile); [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "purge.check_owner"))]
async fn check_owner(
    conn: &mut PgConnection,
    catalog: &CatalogRow,
    user_id: &str,
) -> Result<(), OkfError> {
    let not_owner = || OkfError::Forbidden {
        reason: format!(
            "only an owner of the team that owns catalog {:?} may purge an attachment",
            catalog.name
        ),
    };
    let team = catalogs::lock_owner(&mut *conn, &catalog.name, user_id, not_owner).await?;
    // The membership is held; hold the catalog's row too, so the team cannot
    // change between this check and the commit.
    let owner: Option<Option<String>> =
        sqlx::query_scalar("SELECT owner_team_id FROM catalogs WHERE id = $1 FOR SHARE")
            .bind(catalog.id)
            .fetch_optional(&mut *conn)
            .await?;
    if owner.flatten().as_deref() != Some(team.as_str()) {
        return Err(not_owner());
    }
    Ok(())
}

/// The tombstone for `content` if it is a live manifest of `digest`.
///
/// # Arguments
/// * `content` - a stored document, revision or entry.
/// * `digest` - the purged digest.
///
/// # Returns
/// The tombstone's bytes; `None` for anything else (a tombstone already, a
/// manifest of other bytes, or content that is not a manifest).
///
/// # Errors
/// [`OkfError::Refused`] if the tombstone does not serialize (it cannot).
#[tracing::instrument(level = "trace", skip_all)]
fn tombstone_of(content: &[u8], digest: &Digest) -> Result<Option<Vec<u8>>, OkfError> {
    let Ok(Manifest::Live {
        media_type,
        sha256,
        size,
        ..
    }) = Manifest::from_bytes(content)
    else {
        return Ok(None);
    };
    if sha256 != *digest {
        return Ok(None);
    }
    Manifest::Purged {
        media_type,
        purged: true,
        sha256,
        size,
    }
    .to_bytes()
    .map(Some)
}

/// Rewrites every current document, revision and open changeset entry whose
/// manifest names `digest` into its tombstone, in place.
///
/// **This is the one sanctioned history mutation**: revisions are otherwise
/// append-only. Nothing refuses it (revisions carry no trigger or check);
/// publish and revert treat the rewritten rows as ordinary tombstones, and the
/// `attachment_manifest` flags are kept, so reverting to a purged revision
/// restores the tombstone. Rows are found by a byte search for the digest's
/// hex among flagged manifests, then confirmed by parsing, so the search
/// cannot rewrite a manifest of other bytes. Each table is walked in keyset
/// batches of [`BATCH`] rows, so memory does not grow with the length of a
/// history, and the report is a [`Collector`] with capped lists. Entry rows
/// are updated by key, never their changeset's row (P6).
///
/// # Arguments
/// * `conn` - the purge's store transaction, after the digest lock.
/// * `catalog_id` - the catalog.
/// * `digest` - the purged digest.
///
/// # Returns
/// The collected, bounded report.
///
/// # Errors
/// [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "purge.rewrite_manifests", catalog_id = catalog_id))]
async fn rewrite_manifests<C>(
    conn: &mut C,
    catalog_id: i64,
    digest: &Digest,
) -> Result<Collector, OkfError>
where
    C: Send,
    for<'c> &'c mut C: sqlx::PgExecutor<'c>,
{
    let needle = digest.to_string();
    let mut collected = Collector::default();
    // Distinct paths are counted in the database, not in memory: the same
    // path recurs across documents, revisions and entries, and the list is
    // capped.
    sqlx::query("CREATE TEMP TABLE purge_paths (path text PRIMARY KEY) ON COMMIT DROP")
        .execute(&mut *conn)
        .await?;

    // Documents, then revisions, then entries (plan P6's row order).
    let mut after = String::new();
    loop {
        let batch: Vec<(String, Vec<u8>)> = sqlx::query_as(
            "SELECT path, content FROM documents \
             WHERE catalog_id = $1 AND kind = 'attachment' AND path > $3 \
               AND position(convert_to($2, 'UTF8') IN content) > 0 \
             ORDER BY path LIMIT $4 FOR UPDATE",
        )
        .bind(catalog_id)
        .bind(&needle)
        .bind(&after)
        .bind(BATCH)
        .fetch_all(&mut *conn)
        .await?;
        let Some((last, _)) = batch.last() else { break };
        after = last.clone();
        let mut rewritten_paths: Vec<String> = Vec::with_capacity(batch.len());
        for (path, content) in batch {
            let Some(tombstone) = tombstone_of(&content, digest)? else {
                continue;
            };
            sqlx::query("UPDATE documents SET content = $3 WHERE catalog_id = $1 AND path = $2")
                .bind(catalog_id)
                .bind(&path)
                .bind(&tombstone)
                .execute(&mut *conn)
                .await?;
            collected.note(&path, None);
            rewritten_paths.push(path);
        }
        record_paths(&mut *conn, &rewritten_paths).await?;
    }

    let (mut after_path, mut after_revision) = (String::new(), i32::MIN);
    loop {
        let batch: Vec<(String, i32, Vec<u8>)> = sqlx::query_as(
            "SELECT path, revision, content FROM revisions \
             WHERE catalog_id = $1 AND attachment_manifest AND content IS NOT NULL \
               AND (path, revision) > ($3, $4) \
               AND position(convert_to($2, 'UTF8') IN content) > 0 \
             ORDER BY path, revision LIMIT $5 FOR UPDATE",
        )
        .bind(catalog_id)
        .bind(&needle)
        .bind(&after_path)
        .bind(after_revision)
        .bind(BATCH)
        .fetch_all(&mut *conn)
        .await?;
        let Some((last_path, last_revision, _)) = batch.last() else {
            break;
        };
        after_path = last_path.clone();
        after_revision = *last_revision;
        let mut rewritten_paths: Vec<String> = Vec::with_capacity(batch.len());
        for (path, revision, content) in batch {
            let Some(tombstone) = tombstone_of(&content, digest)? else {
                continue;
            };
            sqlx::query(
                "UPDATE revisions SET content = $4 \
                 WHERE catalog_id = $1 AND path = $2 AND revision = $3",
            )
            .bind(catalog_id)
            .bind(&path)
            .bind(revision)
            .bind(&tombstone)
            .execute(&mut *conn)
            .await?;
            collected.note(&path, Some(revision));
            rewritten_paths.push(path);
        }
        record_paths(&mut *conn, &rewritten_paths).await?;
    }

    let (mut after_changeset, mut after_path) = (i64::MIN, String::new());
    loop {
        let batch: Vec<(i64, String, Vec<u8>)> = sqlx::query_as(
            "SELECT e.changeset_id, e.path, e.content FROM changeset_entries e \
             JOIN changesets c ON c.id = e.changeset_id \
             WHERE c.catalog_id = $1 AND c.state = 'open' \
               AND e.attachment_manifest AND e.content IS NOT NULL \
               AND (e.changeset_id, e.path) > ($3, $4) \
               AND position(convert_to($2, 'UTF8') IN e.content) > 0 \
             ORDER BY e.changeset_id, e.path LIMIT $5 FOR UPDATE OF e",
        )
        .bind(catalog_id)
        .bind(&needle)
        .bind(after_changeset)
        .bind(&after_path)
        .bind(BATCH)
        .fetch_all(&mut *conn)
        .await?;
        let Some((last_changeset, last_path, _)) = batch.last() else {
            break;
        };
        after_changeset = *last_changeset;
        after_path = last_path.clone();
        let mut rewritten_paths: Vec<String> = Vec::with_capacity(batch.len());
        for (changeset_id, path, content) in batch {
            let Some(tombstone) = tombstone_of(&content, digest)? else {
                continue;
            };
            sqlx::query(
                "UPDATE changeset_entries SET content = $3 \
                 WHERE changeset_id = $1 AND path = $2",
            )
            .bind(changeset_id)
            .bind(&path)
            .bind(&tombstone)
            .execute(&mut *conn)
            .await?;
            collected.note(&path, None);
            rewritten_paths.push(path);
        }
        record_paths(&mut *conn, &rewritten_paths).await?;
    }
    let distinct: i64 = sqlx::query_scalar("SELECT count(*) FROM purge_paths")
        .fetch_one(&mut *conn)
        .await?;
    collected.path_count = u64::try_from(distinct).unwrap_or(0);
    collected.truncated = collected.path_count > collected.paths.len() as u64;
    Ok(collected)
}

/// Adds one batch's rewritten paths to the `purge_paths` table (duplicates
/// are ignored), so the distinct count stays exact however many there are.
///
/// # Arguments
/// * `conn` - the purge's store transaction.
/// * `paths` - the paths the batch rewrote.
///
/// # Errors
/// [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "purge.record_paths"))]
async fn record_paths<C>(conn: &mut C, paths: &[String]) -> Result<(), OkfError>
where
    C: Send,
    for<'c> &'c mut C: sqlx::PgExecutor<'c>,
{
    sqlx::query(
        "INSERT INTO purge_paths SELECT DISTINCT unnest($1::text[]) ON CONFLICT DO NOTHING",
    )
    .bind(paths)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Deletes the digest's blob row (its text cascades) and the inventoried
/// intents (the `purge_intents` table), set-wise in the database.
///
/// # Arguments
/// * `conn` - the purge's store transaction.
/// * `catalog_id` - the catalog.
/// * `digest` - the purged digest.
///
/// # Returns
/// How many blob rows were deleted (zero or one).
///
/// # Errors
/// [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "purge.delete_rows", catalog_id = catalog_id))]
async fn delete_rows<C>(conn: &mut C, catalog_id: i64, digest: &Digest) -> Result<u64, OkfError>
where
    C: Send,
    for<'c> &'c mut C: sqlx::PgExecutor<'c>,
{
    sqlx::query(
        "DELETE FROM attachment_uploads \
         WHERE catalog_id = $1 AND id IN (SELECT id FROM purge_intents)",
    )
    .bind(catalog_id)
    .execute(&mut *conn)
    .await?;
    let blobs = sqlx::query("DELETE FROM attachment_blobs WHERE catalog_id = $1 AND sha256 = $2")
        .bind(catalog_id)
        .bind(digest.as_bytes().as_slice())
        .execute(&mut *conn)
        .await?;
    Ok(blobs.rows_affected())
}

/// Deletes every version of the `tmp/{id}` object of each inventoried intent,
/// in keyset batches of [`BATCH`] ids over the `purge_intents` table (so
/// neither the ids nor the keys are held in memory at once).
///
/// # Arguments
/// * `conn` - the purge's store transaction.
/// * `bucket` - the catalog's bucket.
///
/// # Errors
/// [`OkfError::AttachmentsUnavailable`] when a delete fails (the caller rolls
/// the purge back); [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "purge.delete_intent_objects"))]
async fn delete_intent_objects<C>(conn: &mut C, bucket: &BucketHandle) -> Result<(), OkfError>
where
    C: Send,
    for<'c> &'c mut C: sqlx::PgExecutor<'c>,
{
    let mut after = Uuid::nil();
    loop {
        let batch: Vec<Uuid> =
            sqlx::query_scalar("SELECT id FROM purge_intents WHERE id > $1 ORDER BY id LIMIT $2")
                .bind(after)
                .bind(BATCH)
                .fetch_all(&mut *conn)
                .await?;
        let Some(last) = batch.last() else {
            return Ok(());
        };
        after = *last;
        let keys: Vec<ObjectKey> = batch
            .iter()
            .map(|intent| ObjectKey::tmp(&bucket.prefix, *intent))
            .collect();
        delete_objects(bucket, &keys).await?;
    }
}

/// The audit entry's details: the digest, the paths and revisions (capped), and
/// the reason (capped).
///
/// # Arguments
/// * `report` - what the purge rewrote.
/// * `digest` - the purged digest.
/// * `reason` - why, if given.
///
/// # Returns
/// A small JSON object; never a secret or an email address.
#[tracing::instrument(level = "trace", skip_all)]
pub(crate) fn audit_details(
    report: &PurgeReport,
    digest: &Digest,
    reason: Option<&str>,
) -> serde_json::Value {
    let listed: Vec<PurgedPath> = report
        .paths
        .iter()
        .take(AUDIT_PATHS)
        .map(|path| PurgedPath {
            path: path.path.clone(),
            revisions: path
                .revisions
                .iter()
                .take(AUDIT_REVISIONS)
                .copied()
                .collect(),
            revision_count: path.revision_count,
        })
        .collect();
    let mut details = serde_json::json!({
        "sha256": digest.to_string(),
        "paths": listed,
        "path_count": report.path_count,
        "rewritten": report.rewritten,
        "truncated": report.truncated,
    });
    if let Some(reason) = reason {
        details["reason"] =
            serde_json::Value::from(reason.chars().take(AUDIT_REASON_CHARS).collect::<String>());
    }
    details
}

/// Whether any revision or the current document of `path`
/// names `digest` (live or already a tombstone), so a purge request can say
/// "no such attachment" for a path and digest that do not go together.
///
/// # Arguments
/// * `executor` - the catalog's store.
/// * `catalog_id` - the catalog.
/// * `path` - the attachment path, without the leading `/`.
/// * `digest` - the digest the caller names.
///
/// # Returns
/// `true` when a manifest of `path` names `digest`.
///
/// # Errors
/// [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "purge.path_names_digest", catalog_id = catalog_id))]
pub async fn path_names_digest<'e>(
    executor: impl sqlx::PgExecutor<'e>,
    catalog_id: i64,
    path: &str,
    digest: &Digest,
) -> Result<bool, OkfError> {
    // A tombstone names the digest too, so a repeat is accepted. The byte
    // search is exact on the digest's hex: it is 64 hex characters.
    Ok(sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM revisions \
                        WHERE catalog_id = $1 AND path = $2 AND attachment_manifest \
                          AND content IS NOT NULL \
                          AND position(convert_to($3, 'UTF8') IN content) > 0) \
             OR EXISTS (SELECT 1 FROM documents \
                        WHERE catalog_id = $1 AND path = $2 AND kind = 'attachment' \
                          AND position(convert_to($3, 'UTF8') IN content) > 0)",
    )
    .bind(catalog_id)
    .bind(path)
    .bind(digest.to_string())
    .fetch_one(executor)
    .await?)
}

/// The digest the document at `path` names now: a live manifest's or a
/// tombstone's. An admin purge by path resolves it once, before its request
/// is written, so a later replace or move of the path cannot change which
/// bytes are purged.
///
/// # Arguments
/// * `executor` - the catalog's store.
/// * `catalog_id` - the catalog.
/// * `path` - the attachment path, without the leading `/`.
///
/// # Returns
/// The digest, or `None` when no live document is an attachment manifest at
/// `path`.
///
/// # Errors
/// [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "purge.current_digest", catalog_id = catalog_id))]
pub async fn current_digest<'e>(
    executor: impl sqlx::PgExecutor<'e>,
    catalog_id: i64,
    path: &str,
) -> Result<Option<Digest>, OkfError> {
    let content: Option<Vec<u8>> = sqlx::query_scalar(
        "SELECT content FROM documents \
         WHERE catalog_id = $1 AND path = $2 AND kind = 'attachment' AND deleted_at IS NULL",
    )
    .bind(catalog_id)
    .bind(path)
    .fetch_optional(executor)
    .await?;
    Ok(
        content.and_then(|bytes| match Manifest::from_bytes(&bytes) {
            Ok(Manifest::Live { sha256, .. } | Manifest::Purged { sha256, .. }) => Some(sha256),
            Err(_) => None,
        }),
    )
}

/// The catalogs of one store that hold `digest` in either inventory: an
/// `attachment_blobs` row, or an `attachment_uploads` row naming it. After a
/// crash between promotion and the staging commit an intent is the only
/// record of the content object and its temporary copy, so both count.
///
/// # Arguments
/// * `executor` - the store.
/// * `digest` - the bytes' SHA-256.
///
/// # Returns
/// The catalog ids, ascending.
///
/// # Errors
/// [`OkfError::Database`] (a store that cannot be reached surfaces as
/// [`OkfError::StoreUnavailable`] through the store's executor).
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "purge.catalogs_holding"))]
pub async fn catalogs_holding<'e>(
    executor: impl sqlx::PgExecutor<'e>,
    digest: &Digest,
) -> Result<Vec<i64>, OkfError> {
    Ok(sqlx::query_scalar(
        "SELECT catalog_id FROM attachment_blobs WHERE sha256 = $1 \
         UNION SELECT catalog_id FROM attachment_uploads WHERE sha256 = $1 ORDER BY 1",
    )
    .bind(digest.as_bytes().as_slice())
    .fetch_all(executor)
    .await?)
}
