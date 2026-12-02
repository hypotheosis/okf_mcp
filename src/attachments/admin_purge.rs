//! Admin purge for legal requests (plan Task 15, spec Decision 23): purges
//! one digest from every catalog that holds it, on every store, and tells
//! each catalog's owners, durably.
//!
//! The catalog side is [`purge::purge_in_catalog`] with `owner: None` and the
//! request id as the receipt, so it is idempotent by request id. The account
//! side is [`attachment_purges`]: the request is written first, and
//! [`drive`] runs it from whichever step it stopped at, so the same function
//! serves the first run, a retry, and the housekeeping resumption
//! ([`resume_open`], `Task::ResumeAdminPurges`).
//!
//! Steps of [`drive`], each recorded before the next:
//!
//! 1. discovery, per pending store (digest requests): both inventories,
//!    blobs and upload intents, name the catalogs; an unreachable store stays
//!    pending and keeps the request open;
//! 2. the purge of each target, which writes its receipt;
//! 3. the notice of each target (account audit entry and owner mail, once);
//! 4. completion, when every store is discovered and every target notified.
//!
//! A step that fails is logged and left pending: the request is a promise the
//! server keeps, not an operation the caller must repeat.

use serde::Serialize;
use uuid::Uuid;

use crate::app::App;
use crate::attachments::manifest::{AttachmentPath, Digest};
use crate::attachments::purge::{self, PurgeArgs, PurgeReport};
use crate::error::OkfError;
use crate::store::attachment_purges::{
    self, check_reason, NewRequest, NoticeContext, Progress, Request, Scope, TargetRow,
};
use crate::store::audit::AuditActor;
use crate::store::catalogs;
use crate::stores::StoreName;
use crate::telemetry::subscriber::split_event;

/// How many targets one page of [`drive`] loads.
const PAGE: i64 = 500;

/// How many catalogs' reports a reply carries; the rest are counted.
pub const MAX_REPORTS: usize = 100;

/// How old an open request must be before housekeeping resumes it, so the
/// request's own run is not raced.
pub const RESUME_AFTER: chrono::TimeDelta = chrono::TimeDelta::minutes(5);

/// How long a resumption attempt holds its request: no other pass (on any
/// replica) takes it again within this. Longer than the [`RESUME_BUDGET`] a
/// request is driven for, so a request is driven by one worker at a time.
pub(crate) const RESUME_LEASE: chrono::TimeDelta = chrono::TimeDelta::minutes(15);

/// How many open requests one resumption pass takes.
pub(crate) const RESUME_BATCH: i64 = 20;

/// How long one request may be driven within a resumption pass, well under
/// [`RESUME_LEASE`]: a request that exceeds it is dropped (its transactions
/// roll back, and every step is idempotent) and stays pending for a later
/// pass, so one stalled request cannot hold up the rest of the pass.
pub(crate) const RESUME_BUDGET: std::time::Duration = std::time::Duration::from_secs(5 * 60);

/// What to purge.
#[derive(Debug, Clone, Copy)]
pub enum Aim<'a> {
    /// This digest, across the server.
    Digest(Digest),
    /// The digest the attachment at `path` in `catalog` names now, in that
    /// catalog only.
    Path {
        /// The catalog's name.
        catalog: &'a str,
        /// The attachment's path, with or without the leading `/`.
        path: &'a str,
    },
}

/// A request to start.
#[derive(Debug, Clone, Copy)]
pub struct Ask<'a> {
    /// Why (a legal reference); required.
    pub reason: &'a str,
    /// What.
    pub aim: Aim<'a>,
}

/// What a run of a request did, and what is left.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Outcome {
    /// The request's progress: its id, the stores still pending discovery and
    /// the catalogs still to purge or notify. Finished by housekeeping.
    #[serde(flatten)]
    pub progress: Progress,
    /// The report of each catalog this run purged or reported, in catalog-id
    /// order, at most [`MAX_REPORTS`].
    pub catalogs: Vec<PurgeReport>,
    /// How many catalogs this run reported in all (more than `catalogs` when
    /// it was cut).
    pub catalog_count: u64,
}

/// Starts an admin purge: authorizes it, records it durably, and runs it.
///
/// # Arguments
/// * `app` - the server.
/// * `actor` - who asks: an admin user's credential, or the command line.
///   Checked here as well as by the route, under the user's lock.
/// * `ask` - why and what.
///
/// # Returns
/// The run's outcome; pending work is finished by housekeeping.
///
/// # Errors
/// [`OkfError::Forbidden`] for an actor that is not operator staff;
/// [`OkfError::LimitExceeded`] for a bad reason;
/// [`OkfError::CatalogNotSelected`], [`OkfError::InvalidPath`] or
/// [`OkfError::NotFound`] for a path request whose catalog or attachment is
/// not there; [`OkfError::StoreUnavailable`] when a path request's store
/// cannot be read; [`OkfError::Database`]. Nothing is written on any of them.
#[tracing::instrument(level = "info", name = "okf.attachments.admin_purge", skip_all)]
pub async fn start(app: &App, actor: &AuditActor, ask: Ask<'_>) -> Result<Outcome, OkfError> {
    check_reason(ask.reason)?;
    // Before the request names anything: a caller that may not purge learns
    // nothing about which catalogs or paths exist. `create` checks again
    // under the user's lock.
    {
        let mut conn = app.accounts().executor().acquire().await?;
        attachment_purges::require_operator(&mut conn, actor).await?;
    }
    let (digest, scope) = match ask.aim {
        Aim::Digest(digest) => (
            digest,
            Scope::Digest {
                stores: app.stores().all().await?,
            },
        ),
        Aim::Path { catalog, path } => resolve_path(app, catalog, path).await?,
    };
    let id = Uuid::new_v4();
    attachment_purges::create(
        app.accounts().executor(),
        &NewRequest {
            id,
            actor,
            reason: ask.reason,
            digest,
            scope,
        },
        app.clock().now(),
    )
    .await?;
    Box::pin(drive(app, id)).await
}

/// Resolves a path request to its digest and its one catalog, once.
///
/// # Arguments
/// * `app` - the server.
/// * `catalog` - the catalog's name.
/// * `path` - the attachment path, with or without the leading `/`.
///
/// # Errors
/// As [`start`].
#[tracing::instrument(level = "debug", skip_all)]
async fn resolve_path(app: &App, catalog: &str, path: &str) -> Result<(Digest, Scope), OkfError> {
    let row = app
        .catalog_row(catalog)
        .await?
        .ok_or_else(|| OkfError::CatalogNotSelected {
            catalog: catalog.to_string(),
        })?;
    let parsed = AttachmentPath::parse(path.trim_start_matches('/')).ok_or_else(|| {
        OkfError::InvalidPath {
            path: path.to_string(),
            reason: "not an attachment path; expected `<concept stem>.files/<filename>`"
                .to_string(),
        }
    })?;
    let db = app.store_db(&row.store).await?;
    let relative = parsed.path();
    let digest = purge::current_digest(db.executor(), row.id, &relative)
        .await?
        .ok_or_else(|| OkfError::NotFound {
            path: format!("/{relative}"),
        })?;
    Ok((
        digest,
        Scope::Path {
            catalog_id: row.id,
            store: row.store.clone(),
            path: format!("/{relative}"),
        },
    ))
}

/// Runs request `id` from whichever step it stopped at. Idempotent: a
/// finished step is not repeated, a receipt makes a repeated purge a no-op,
/// and a notified target is skipped under its row lock, so two runs at once
/// purge and notify once.
///
/// # Arguments
/// * `app` - the server.
/// * `id` - the request.
///
/// # Returns
/// What this run did and what is left.
///
/// # Errors
/// [`OkfError::NotFound`] for an unknown id; [`OkfError::Database`] for a
/// failure reading the request's own rows. A failure in one store or catalog
/// is logged and leaves that step pending, never an error.
#[tracing::instrument(level = "debug", skip_all, fields(request = %id))]
pub async fn drive(app: &App, id: Uuid) -> Result<Outcome, OkfError> {
    let accounts = app.accounts().executor();
    let request = attachment_purges::find(accounts, id)
        .await?
        .ok_or_else(|| OkfError::NotFound {
            path: format!("admin purge {id}"),
        })?;
    let mut reports: Vec<PurgeReport> = Vec::new();
    let mut reported = 0u64;
    if request.completed_at.is_none() {
        discover(app, &request).await?;
        let mut after = i64::MIN;
        loop {
            let page = attachment_purges::targets(accounts, id, after, PAGE).await?;
            let Some(last) = page.last() else { break };
            after = last.catalog_id;
            for target in page.iter().filter(|t| !(t.purged && t.notified)) {
                match finish_target(app, &request, target).await {
                    Ok(Some(report)) => {
                        reported += 1;
                        if reports.len() < MAX_REPORTS {
                            reports.push(report);
                        }
                    }
                    Ok(None) => {}
                    Err(error) => note_pending(&request, target.catalog_id, &error),
                }
            }
        }
        // A request with no target at all (no catalog holds the bytes) ends here.
        let mut conn = accounts.acquire().await?;
        attachment_purges::finish_if_done(&mut conn, id, app.clock().now()).await?;
    }
    let progress = attachment_purges::progress(accounts, id)
        .await?
        .ok_or_else(|| OkfError::NotFound {
            path: format!("admin purge {id}"),
        })?;
    Ok(Outcome {
        progress,
        catalogs: reports,
        catalog_count: reported,
    })
}

/// Searches each store the request has not searched yet, and records its
/// catalogs as targets. An unreachable store stays pending.
///
/// # Arguments
/// * `app` - the server.
/// * `request` - the request.
///
/// # Errors
/// [`OkfError::Database`] reading or writing the request's own rows.
#[tracing::instrument(level = "debug", skip_all)]
async fn discover(app: &App, request: &Request) -> Result<(), OkfError> {
    let accounts = app.accounts().executor();
    for store in attachment_purges::pending_stores(accounts, request.id).await? {
        let found = search_store(app, &store, &request.digest).await;
        match found {
            Ok(catalogs) => {
                attachment_purges::record_discovery(
                    accounts,
                    request.id,
                    &store,
                    &catalogs,
                    app.clock().now(),
                )
                .await?;
            }
            Err(error) => {
                split_event!(
                    warn,
                    { kind = error.kind(), request = %request.id, },
                    { %error, store = store.as_str(), },
                    "admin purge: a store could not be searched; it stays pending"
                );
            }
        }
    }
    Ok(())
}

/// The catalogs of `store` that hold `digest`.
///
/// # Errors
/// [`OkfError::StoreUnavailable`] for a store that cannot be reached;
/// [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all)]
async fn search_store(app: &App, store: &StoreName, digest: &Digest) -> Result<Vec<i64>, OkfError> {
    let db = app.store_db(store).await?;
    purge::catalogs_holding(db.executor(), digest).await
}

/// Purges one target if it is not purged, then notifies if it is not
/// notified.
///
/// # Arguments
/// * `app` - the server.
/// * `request` - the request.
/// * `target` - the catalog.
///
/// # Returns
/// The catalog's report, or `None` when the catalog is gone (or deleted with
/// its cleanup still owed, which leaves the target pending).
///
/// # Errors
/// As [`purge::purge_in_catalog`], and [`OkfError::StoreUnavailable`] reading
/// the receipt; the step stays pending.
#[tracing::instrument(level = "debug", skip_all, fields(catalog_id = target.catalog_id))]
async fn finish_target(
    app: &App,
    request: &Request,
    target: &TargetRow,
) -> Result<Option<PurgeReport>, OkfError> {
    let accounts = app.accounts().executor();
    if !target.purged {
        let Some(row) = catalogs::row_by_id(accounts, target.catalog_id).await? else {
            // Deleted since discovery. A deletion only marks the catalog and
            // owes the removal of its objects and data (`store_cleanups`),
            // which can fail for as long as the bucket is out: the bytes are
            // gone only once that cleanup has finished, so until then the
            // target stays pending. Nobody is left to tell.
            if attachment_purges::cleanup_owed(accounts, target.catalog_id).await? {
                return Ok(None);
            }
            attachment_purges::mark_gone(
                accounts,
                request.id,
                target.catalog_id,
                app.clock().now(),
            )
            .await?;
            return Ok(None);
        };
        let args = PurgeArgs {
            actor: &request.actor,
            reason: Some(&request.reason),
            owner: None,
            receipt: Some(request.id),
        };
        Box::pin(purge::purge_in_catalog(app, &row, &request.digest, &args)).await?;
        attachment_purges::mark_purged(accounts, request.id, target.catalog_id, app.clock().now())
            .await?;
    }
    // Always the stored receipt, so a resumed notice lists the paths the
    // original run purged, never what a repeat finds.
    let report = receipt_of(app, request, target).await?;
    let brand = app.config().auth.default_brand();
    attachment_purges::notify_target(
        accounts,
        &NoticeContext {
            request,
            target,
            now: app.clock().now(),
            brand: &brand,
        },
        report.as_ref(),
    )
    .await?;
    Ok(report)
}

/// The receipt a target's catalog stored for the request.
///
/// # Returns
/// The report, or `None` when the catalog's data is gone (its receipt goes
/// with it).
///
/// # Errors
/// [`OkfError::StoreUnavailable`] for a store that cannot be reached;
/// [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all)]
async fn receipt_of(
    app: &App,
    request: &Request,
    target: &TargetRow,
) -> Result<Option<PurgeReport>, OkfError> {
    let db = app.store_db(&target.store).await?;
    let mut conn = db.acquire().await?;
    purge::stored_receipt(&mut conn, request.id, target.catalog_id).await
}

/// Logs a step that stays pending (never with the error text in the exported
/// half of the event).
#[tracing::instrument(level = "debug", skip_all)]
fn note_pending(request: &Request, catalog_id: i64, error: &OkfError) {
    split_event!(
        warn,
        { kind = error.kind(), request = %request.id, catalog_id = catalog_id, },
        { %error, },
        "admin purge: a catalog's step failed; it stays pending"
    );
}

/// Resumes open requests older than [`RESUME_AFTER`], up to [`RESUME_BATCH`] a
/// pass, the least recently attempted first (so stuck requests take turns with
/// the rest): what `Task::ResumeAdminPurges` runs.
///
/// Requests are claimed one at a time, and each is driven for at most
/// [`RESUME_BUDGET`], which is shorter than its lease. So within its budget a
/// request is driven by one worker only, a request that stalls does not
/// hold up the others, and one that runs out of budget stays pending until
/// its lease expires. Every step is idempotent either way.
///
/// # Arguments
/// * `app` - the server.
///
/// # Returns
/// How many requests were run.
///
/// # Errors
/// [`OkfError::Database`] claiming a request. One request's failure or
/// timeout is logged and the others still run.
#[tracing::instrument(level = "debug", skip_all)]
pub async fn resume_open(app: &App) -> Result<usize, OkfError> {
    resume_open_within(app, RESUME_BUDGET).await
}

/// [`resume_open`] with the per-request `budget` given.
///
/// # Errors
/// As [`resume_open`].
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn resume_open_within(
    app: &App,
    budget: std::time::Duration,
) -> Result<usize, OkfError> {
    let before = app.clock().now() - RESUME_AFTER;
    let mut run = 0;
    for _ in 0..RESUME_BATCH {
        let claimed = attachment_purges::claim_open(
            app.accounts().executor(),
            before,
            app.clock().now(),
            RESUME_LEASE,
            1,
        )
        .await?;
        let Some(id) = claimed.first().copied() else {
            break;
        };
        run += 1;
        match tokio::time::timeout(budget, Box::pin(drive(app, id))).await {
            Ok(Ok(_)) => {}
            Ok(Err(error)) => {
                split_event!(
                    warn,
                    { kind = error.kind(), request = %id, },
                    { %error, },
                    "admin purge: resuming a request failed; it is tried again"
                );
            }
            Err(_) => {
                tracing::warn!(
                    request = %id,
                    budget_secs = budget.as_secs(),
                    "admin purge: a request ran out of its budget; it stays pending for a later pass"
                );
            }
        }
    }
    Ok(run)
}
