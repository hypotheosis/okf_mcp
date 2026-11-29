//! Short, catalog-serialized transactions for leased maintenance batches.

use std::collections::HashSet;

use chrono::{DateTime, Duration, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sqlx::Row;

use super::{
    candidates, lease_end, lock, receipt, recover, refused, replay, validate, AuditTarget, RunWatch,
};
use crate::error::OkfError;
use crate::maintenance::select;
use crate::maintenance::types::{new_id, Disposition};
use crate::maintenance::types::{
    Actor, Assessment, ClaimResult, Evidence, Lane, Lease, RevisionPin, RunState, WorkOutcome,
};
use crate::stores::CatalogDb;

/// A deterministic page (ascending unless a run listing asks for newest
/// first); the cursor is the last returned row ID.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Page<T> {
    /// Rows ordered by creation time, then ID.
    pub items: Vec<T>,
    /// A catalog-scoped cursor, present only when another row exists.
    pub next_after: Option<String>,
}

/// A historical run and its bounded primary work, without lease credentials.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct RunReport {
    /// Server-recorded run metadata and outcome counts.
    pub run: RunSummary,
    /// At most 50 primary attempts, ordered by attempt time, then ID.
    pub work: Vec<WorkReport>,
}

/// A primary attempt with its original assessment evidence.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct WorkReport {
    /// Opaque work ID.
    pub id: String,
    /// Original database-form path and immutable revision.
    pub pin: RevisionPin,
    /// Selection lanes recorded at claim time.
    pub reasons: Vec<Lane>,
    /// Terminal outcome, absent while leased.
    pub outcome: Option<WorkOutcome>,
    /// Attributed investigator assessment, never human verification.
    pub assessment: Option<Assessment>,
    /// Submitted summary, absent before submission.
    pub summary: Option<String>,
    /// Original assessment evidence, not the findings' separate evidence.
    pub evidence: Vec<Evidence>,
    /// Finding IDs ordered by creation time, then ID; retrieve via reports.
    pub finding_ids: Vec<String>,
}

#[tracing::instrument(level = "debug", skip_all)]
pub(super) fn decode<T: serde::de::DeserializeOwned>(text: String) -> Result<T, OkfError> {
    serde_json::from_value(json!(text)).map_err(|_| refused("invalid stored maintenance enum"))
}

#[tracing::instrument(level = "debug", skip_all)]
pub(super) fn required_id(id: &str) -> Result<(), OkfError> {
    no_nul(&[id])?;
    if id.trim().is_empty() {
        return Err(refused("maintenance ID must not be blank"));
    }
    Ok(())
}

/// Refuses an id or token holding a NUL as unknown, before SQL: Postgres
/// refuses a NUL in text, which would be a 500 (issue #339). Ids are
/// generated hex, but fixtures and older rows use other text, so a NUL is
/// the only shape ruled out.
///
/// # Arguments
/// * `values` - client-sent ids or tokens.
///
/// # Errors
/// [`OkfError::NotFound`], as for an unknown id.
#[tracing::instrument(level = "trace", skip_all)]
pub(super) fn no_nul(values: &[&str]) -> Result<(), OkfError> {
    if values.iter().any(|value| value.contains('\0')) {
        return Err(not_found());
    }
    Ok(())
}

#[cfg_attr(
    dylint_lib = "hyp_tracing",
    allow(
        uninstrumented_fn,
        reason = "trivial conversion: builds an error value, no I/O"
    )
)]
pub(super) fn not_found() -> OkfError {
    OkfError::NotFound {
        path: "maintenance/report".into(),
    }
}

#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "runs.snapshot"))]
pub(super) async fn snapshot(db: &CatalogDb) -> Result<crate::stores::StoreTx, OkfError> {
    let mut tx = db.begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
        .execute(&mut tx)
        .await?;
    Ok(tx)
}

/// The order a page of runs is listed in.
///
/// `Asc` is the default, and what MCP clients have always received.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RunOrder {
    /// Oldest first: ascending by `(created_at, id)`.
    #[default]
    Asc,
    /// Newest first: descending by `(created_at, id)`.
    Desc,
}

/// Which rows a page of IDs lists.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Listing {
    /// Maintenance runs, in the given order.
    Runs(RunOrder),
    /// Findings; with a disposition, only those whose current one it is.
    Findings(Option<Disposition>),
}

/// Runs, oldest first.
const RUNS_PAGE: &str = "SELECT id FROM maintenance_runs WHERE catalog_id=$1 AND \
    ($2::timestamptz IS NULL OR (created_at,id)>($2,$3)) ORDER BY created_at,id LIMIT $4";

/// Runs, newest first; the cursor row is the last one of the previous page.
const RUNS_PAGE_DESC: &str = "SELECT id FROM maintenance_runs WHERE catalog_id=$1 AND \
    ($2::timestamptz IS NULL OR (created_at,id)<($2,$3)) ORDER BY created_at DESC,id DESC LIMIT $4";

/// Findings, oldest first, narrowed by `$5` (a disposition, or NULL for all).
const FINDINGS_PAGE: &str = concat!(
    "SELECT f.id FROM maintenance_findings f WHERE f.catalog_id=$1 AND \
     ($2::timestamptz IS NULL OR (f.created_at,f.id)>($2,$3)) AND ($5::text IS NULL OR ",
    current_disposition!(),
    "=$5) ORDER BY f.created_at,f.id LIMIT $4"
);

/// One page of run or finding IDs, ascending by `(created_at,id)` (runs
/// may ask for descending).
///
/// The cursor `after` is any row of the listed kind in the catalog, so a
/// finding cursor survives that finding changing disposition; `limit` and
/// `next_after` count only the rows `listing` keeps.
///
/// # Errors
/// `Refused` for a limit outside 1..=200, `NotFound` for an unknown cursor,
/// or a database error.
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "runs.page_ids"))]
pub(super) async fn page_ids<C>(
    conn: &mut C,
    catalog: i64,
    after: Option<&str>,
    limit: u32,
    listing: Listing,
) -> Result<Page<String>, OkfError>
where
    C: Send,
    for<'c> &'c mut C: sqlx::PgExecutor<'c>,
{
    if !(1..=200).contains(&limit) {
        return Err(refused(
            "maintenance page size must be 1..=200 (default 20)",
        ));
    }
    // The findings filter's text form, or `None` for runs (whose query has
    // no `$5`). `transpose` turns Option<Result<..>> into Result<Option<..>>,
    // so `?` can raise the (impossible) encoding error.
    let (cursor_sql, page_sql, filter) = match listing {
        Listing::Runs(order) => (
            "SELECT created_at,id FROM maintenance_runs WHERE catalog_id=$1 AND id=$2",
            match order {
                RunOrder::Asc => RUNS_PAGE,
                RunOrder::Desc => RUNS_PAGE_DESC,
            },
            None,
        ),
        Listing::Findings(disposition) => (
            "SELECT created_at,id FROM maintenance_findings WHERE catalog_id=$1 AND id=$2",
            FINDINGS_PAGE,
            Some(disposition.map(super::reports::enum_text).transpose()?),
        ),
    };
    let cursor: Option<(DateTime<Utc>, String)> = if let Some(id) = after {
        // A cursor holding a NUL names no row (Postgres refuses a NUL, #339).
        no_nul(&[id])?;
        Some(
            sqlx::query_as(cursor_sql)
                .bind(catalog)
                .bind(id)
                .fetch_optional(&mut *conn)
                .await?
                .ok_or_else(not_found)?,
        )
    } else {
        None
    };
    let query = sqlx::query_scalar::<_, String>(page_sql)
        .bind(catalog)
        .bind(cursor.as_ref().map(|c| c.0))
        .bind(cursor.as_ref().map(|c| c.1.as_str()))
        .bind(i64::from(limit) + 1);
    // Only the findings query has a `$5`; binding it for runs would be a
    // parameter-count error from Postgres.
    let query = match filter {
        Some(filter) => query.bind(filter),
        None => query,
    };
    let mut items: Vec<String> = query.fetch_all(conn).await?;
    let next_after = if items.len() > limit as usize {
        items.pop();
        items.last().cloned()
    } else {
        None
    };
    Ok(Page { items, next_after })
}

/// Lists runs within one explicit catalog, ascending by `(created_at,id)`
/// for `RunOrder::Asc` and descending (newest first) for `RunOrder::Desc`.
///
/// In either order `after` is the previous page's `next_after` and the page
/// continues past it in that order.
///
/// `limit` must be 1..=200; callers supply 20 when a page size is omitted.
/// `after` is an existing row ID in this catalog, never an offset or timestamp.
/// Results use one read-only snapshot and do not recover or renew leases.
///
/// # Errors
/// `NotFound` for absent/foreign cursors, `Refused` for invalid limits,
/// or a database error. An empty catalog returns an empty page.
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "runs.list_runs", catalog_id = catalog_id))]
pub async fn list_runs(
    db: &CatalogDb,
    catalog_id: i64,
    after: Option<&str>,
    limit: u32,
    order: RunOrder,
) -> Result<Page<RunSummary>, OkfError> {
    let mut tx = snapshot(db).await?;
    let ids = page_ids(&mut tx, catalog_id, after, limit, Listing::Runs(order)).await?;
    let mut items = Vec::with_capacity(ids.items.len());
    for id in ids.items {
        items.push(summary(&mut tx, catalog_id, &id).await?);
    }
    tx.commit().await?;
    Ok(Page {
        items,
        next_after: ids.next_after,
    })
}

/// Exports a historical run and its bounded work without any lease tokens.
///
/// `run_id` must be nonblank and belong to `catalog_id`. Source edits/deletions
/// do not erase reports. Findings are exported separately via paged retrieval.
/// The entire result is read from one read-only database snapshot.
///
/// # Errors
/// `Refused` for a blank ID, `NotFound` for an absent/foreign run, or a database error.
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "runs.get_run", catalog_id = catalog_id))]
pub async fn get_run(db: &CatalogDb, catalog_id: i64, run_id: &str) -> Result<RunReport, OkfError> {
    required_id(run_id)?;
    let mut tx = snapshot(db).await?;
    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM maintenance_runs WHERE catalog_id=$1 AND id=$2)",
    )
    .bind(catalog_id)
    .bind(run_id)
    .fetch_one(&mut tx)
    .await?;
    if !exists {
        return Err(not_found());
    }
    let run = summary(&mut tx, catalog_id, run_id).await?;
    let rows = sqlx::query("SELECT id,path,revision,lanes,outcome,assessment,summary FROM maintenance_work WHERE catalog_id=$1 AND run_id=$2 ORDER BY attempted_at,id")
        .bind(catalog_id).bind(run_id).fetch_all(&mut tx).await?;
    let mut work = Vec::with_capacity(rows.len());
    for row in rows {
        let id: String = row.try_get("id")?;
        let evidence = super::reports::load_evidence(&mut tx, catalog_id, &id, None).await?;
        let finding_ids = sqlx::query_scalar("SELECT id FROM maintenance_findings WHERE catalog_id=$1 AND work_id=$2 ORDER BY created_at,id")
            .bind(catalog_id).bind(&id).fetch_all(&mut tx).await?;
        work.push(WorkReport {
            id,
            pin: RevisionPin {
                path: row.try_get("path")?,
                revision: row.try_get("revision")?,
            },
            reasons: row
                .try_get::<Vec<String>, _>("lanes")?
                .into_iter()
                .map(decode)
                .collect::<Result<_, _>>()?,
            outcome: row
                .try_get::<Option<String>, _>("outcome")?
                .map(decode)
                .transpose()?,
            assessment: row
                .try_get::<Option<String>, _>("assessment")?
                .map(decode)
                .transpose()?,
            summary: row.try_get("summary")?,
            evidence,
            finding_ids,
        });
    }
    tx.commit().await?;
    Ok(RunReport { run, work })
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RunSummary {
    pub id: String,
    pub state: RunState,
    pub actor: String,
    pub created_at: String,
    pub deadline: String,
    pub ended_at: Option<String>,
    pub reason: Option<String>,
    pub primary_count: u32,
    pub completed_count: u32,
    pub failed_count: u32,
    pub inconclusive_count: u32,
    pub superseded_count: u32,
}

#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "runs.complete_if_terminal"))]
pub(super) async fn complete_if_terminal<C>(
    conn: &mut C,
    catalog: i64,
    run: &str,
    now: DateTime<Utc>,
) -> Result<(), OkfError>
where
    C: Send,
    for<'c> &'c mut C: sqlx::PgExecutor<'c>,
{
    sqlx::query("UPDATE maintenance_runs SET state='completed',ended_at=$3 WHERE catalog_id=$1 AND id=$2 AND state='running' AND NOT EXISTS (SELECT 1 FROM maintenance_work WHERE catalog_id=$1 AND run_id=$2 AND outcome IS NULL)")
        .bind(catalog).bind(run).bind(now).execute(conn).await?;
    Ok(())
}

#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "runs.expire_submission"))]
pub(super) async fn expire_submission<C>(
    conn: &mut C,
    catalog: i64,
    run: &str,
    work: &str,
    now: DateTime<Utc>,
    budget_exhausted: bool,
) -> Result<(), OkfError>
where
    C: Send,
    for<'c> &'c mut C: sqlx::PgExecutor<'c>,
{
    sqlx::query("UPDATE maintenance_work SET outcome='failed',assessment='not_assessed',reason='lease_expired',ended_at=$4 WHERE catalog_id=$1 AND run_id=$2 AND outcome IS NULL AND ($5 OR id=$3)")
        .bind(catalog).bind(run).bind(work).bind(now).bind(budget_exhausted).execute(&mut *conn).await?;
    if budget_exhausted {
        sqlx::query("UPDATE maintenance_runs SET state='failed',ended_at=$3,end_reason='budget_exhausted' WHERE catalog_id=$1 AND id=$2")
            .bind(catalog).bind(run).bind(now).execute(conn).await?;
    } else {
        complete_if_terminal(conn, catalog, run, now).await?;
    }
    Ok(())
}

#[cfg_attr(
    dylint_lib = "hyp_tracing",
    allow(
        uninstrumented_fn,
        reason = "trivial accessor or conversion: maps a value, no I/O"
    )
)]
fn state(text: &str) -> RunState {
    match text {
        "running" => RunState::Running,
        "completed" => RunState::Completed,
        "failed" => RunState::Failed,
        "cancelled" => RunState::Cancelled,
        _ => unreachable!("run state constrained by schema"),
    }
}

#[tracing::instrument(level = "trace", skip_all, fields(db.system.name = "postgresql", db.operation.name = "runs.summary"))]
async fn summary<C>(conn: &mut C, catalog: i64, id: &str) -> Result<RunSummary, OkfError>
where
    C: Send,
    for<'c> &'c mut C: sqlx::PgExecutor<'c>,
{
    let row = sqlx::query("SELECT actor,state,created_at,deadline,ended_at,end_reason,primary_count FROM maintenance_runs WHERE catalog_id=$1 AND id=$2")
        .bind(catalog).bind(id).fetch_one(&mut *conn).await?;
    let counts = sqlx::query("SELECT count(*) FILTER (WHERE outcome='completed') AS completed, count(*) FILTER (WHERE outcome='failed') AS failed, count(*) FILTER (WHERE outcome='inconclusive') AS inconclusive, count(*) FILTER (WHERE outcome='superseded') AS superseded FROM maintenance_work WHERE catalog_id=$1 AND run_id=$2")
        .bind(catalog).bind(id).fetch_one(conn).await?;
    let date = |at: DateTime<Utc>| at.to_rfc3339();
    Ok(RunSummary {
        id: id.into(),
        state: state(&row.try_get::<String, _>("state")?),
        actor: row.try_get("actor")?,
        created_at: date(row.try_get("created_at")?),
        deadline: date(row.try_get("deadline")?),
        ended_at: row
            .try_get::<Option<DateTime<Utc>>, _>("ended_at")?
            .map(date),
        reason: row.try_get("end_reason")?,
        primary_count: row
            .try_get::<i32, _>("primary_count")?
            .try_into()
            .expect("run count is at most 50"),
        completed_count: counts
            .try_get::<i64, _>("completed")?
            .try_into()
            .expect("run count is at most 50"),
        failed_count: counts
            .try_get::<i64, _>("failed")?
            .try_into()
            .expect("run count is at most 50"),
        inconclusive_count: counts
            .try_get::<i64, _>("inconclusive")?
            .try_into()
            .expect("run count is at most 50"),
        superseded_count: counts
            .try_get::<i64, _>("superseded")?
            .try_into()
            .expect("run count is at most 50"),
    })
}

/// Opens one bounded batch; a retry returns its original leases unchanged.
///
/// The run records the claiming key's id in `maintenance_runs.key_id` when the
/// key still exists, else NULL (the credential id and actor are recorded
/// either way). The key's row is on the account database, so no statement
/// names both sides (plan decision P1, issue #963). It is read `FOR KEY SHARE`
/// in the account transaction that `AuditTarget::read` opens BEFORE the
/// store's connection (`CatalogDb::begin`'s order), and that transaction
/// lasts until after the store commits: the deletion of the key (a user's),
/// which locks the row `FOR UPDATE`, waits for the claim, and the cleanup it
/// owes then finds the run and clears the key from it; a claim that comes
/// after the deletion finds no key and records NULL (issue #972;
/// `maintenance_runs.key_id` has no foreign key now).
///
/// # Errors
/// Refuses invalid limits or conflicting idempotency; propagates database failures.
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "runs.claim", catalog_id = catalog_id))]
pub async fn claim(
    db: &CatalogDb,
    catalog_id: i64,
    actor: &Actor,
    idempotency_key: &str,
    limit: usize,
    review_interval: Duration,
    now: DateTime<Utc>,
) -> Result<ClaimResult, OkfError> {
    validate(actor, idempotency_key)?;
    if !(1..=50).contains(&limit) {
        return Err(refused("maintenance batch size must be 1..=50"));
    }
    if review_interval < Duration::days(1) {
        return Err(refused(
            "maintenance review interval must be at least one day",
        ));
    }
    let payload = json!({"limit": limit});
    // The audit target's account transaction first, then the key's row in it
    // (`None` records a NULL `key_id`), then the store's connection.
    let mut target = AuditTarget::read(db, catalog_id).await?;
    let recorded_key = target.lock_key(&actor.key_id).await?;
    let mut tx = db.begin().await?;
    lock(&mut tx, catalog_id, now).await?;
    let watch = RunWatch::open(&mut tx, catalog_id, target).await?;
    if let Some(previous) = replay(
        &mut tx,
        catalog_id,
        actor,
        "claim",
        idempotency_key,
        &payload,
    )
    .await?
    {
        return Ok(previous);
    }
    recover(&mut tx, catalog_id, now).await?;
    let cursors = candidates::cursors(&mut tx, catalog_id).await?;
    // Load once after locking: deprecated/machinery exclusions are not source changes.
    let locked: Vec<(String, i32)> = sqlx::query_as("SELECT path,revision FROM documents WHERE catalog_id=$1 AND deleted_at IS NULL AND kind='concept' ORDER BY path FOR SHARE")
        .bind(catalog_id).fetch_all(&mut tx).await?;
    let locked: HashSet<_> = locked.into_iter().collect();
    let mut rows = candidates::load(&mut tx, catalog_id, now).await?;
    // Defer inserts absent from the lock statement snapshot, never lock out of order.
    rows.retain(|candidate| locked.contains(&(candidate.pin.path.clone(), candidate.pin.revision)));
    let selection = select::select(&rows, &cursors, now, review_interval, limit)?;
    let id = new_id()?;
    let deadline = now + Duration::seconds(3_600);
    sqlx::query("INSERT INTO maintenance_runs (id,catalog_id,key_id,credential_id,actor,state,deadline,created_at,ended_at,primary_count) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10)")
        .bind(&id).bind(catalog_id).bind(&recorded_key).bind(&actor.key_id).bind(&actor.actor)
        .bind(if selection.items.is_empty() { "completed" } else { "running" })
        .bind(deadline).bind(now).bind(selection.items.is_empty().then_some(now)).bind(selection.items.len() as i32)
        .execute(&mut tx).await?;
    let mut leases = Vec::new();
    for selected in &selection.items {
        let work_id = new_id()?;
        let token = new_id()?;
        let expiry = lease_end(now, deadline);
        let lanes: Vec<&str> = selected
            .reasons
            .iter()
            .map(|r| match r {
                Lane::Changed => "changed",
                Lane::Aging => "aging",
            })
            .collect();
        let group = selected.aging_group.map(|g| match g {
            crate::maintenance::types::AgingGroup::Expiry => "expiry",
            crate::maintenance::types::AgingGroup::Verification => "verification",
        });
        sqlx::query("INSERT INTO maintenance_work (id,run_id,catalog_id,path,revision,lanes,aging_group,lease_token,lease_expires_at,attempted_at) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10)")
            .bind(&work_id).bind(&id).bind(catalog_id).bind(&selected.pin.path).bind(selected.pin.revision)
            .bind(&lanes).bind(group).bind(&token).bind(expiry).bind(now).execute(&mut tx).await?;
        leases.push(Lease {
            run_id: id.clone(),
            work_id,
            token,
            pin: selected.pin.clone(),
            reasons: selected.reasons.clone(),
            expires_at: expiry.to_rfc3339(),
        });
    }
    let result = ClaimResult { run_id: id, leases };
    receipt(
        &mut tx,
        catalog_id,
        actor,
        "claim",
        idempotency_key,
        &payload,
        &result,
    )
    .await?;
    watch.commit(tx, Some(&result.run_id)).await?;
    Ok(result)
}

/// Renews an owned, active lease up to the run deadline.
///
/// # Errors
/// Refuses expired, foreign, or terminal leases; propagates database failures.
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "runs.renew", catalog_id = catalog_id))]
pub async fn renew(
    db: &CatalogDb,
    catalog_id: i64,
    actor: &Actor,
    work_id: &str,
    token: &str,
    idempotency_key: &str,
    now: DateTime<Utc>,
) -> Result<Lease, OkfError> {
    validate(actor, idempotency_key)?;
    no_nul(&[work_id, token])?;
    if work_id.trim().is_empty() || token.trim().is_empty() {
        return Err(refused("work ID and lease token are required"));
    }
    let payload = json!({"work_id": work_id, "token": token});
    // Read before the store transaction: see `AuditTarget`.
    let target = AuditTarget::read(db, catalog_id).await?;
    let mut tx = db.begin().await?;
    lock(&mut tx, catalog_id, now).await?;
    let watch = RunWatch::open(&mut tx, catalog_id, target).await?;
    // Ownership is checked before replay; old tokens must not cross credential boundaries.
    let row = sqlx::query("SELECT w.run_id,w.path,w.revision,w.lanes,w.lease_token,w.lease_expires_at,w.outcome,r.credential_id,r.state,r.deadline FROM maintenance_work w JOIN maintenance_runs r ON r.catalog_id=w.catalog_id AND r.id=w.run_id WHERE w.catalog_id=$1 AND w.id=$2 FOR UPDATE OF r,w")
        .bind(catalog_id).bind(work_id).fetch_optional(&mut tx).await?;
    let Some(row) = row else {
        return Err(refused("no such maintenance lease"));
    };
    if row.try_get::<String, _>("credential_id")? != actor.key_id
        || row.try_get::<String, _>("lease_token")? != token
    {
        return Err(refused("no such maintenance lease"));
    }
    if let Some(previous) = replay(
        &mut tx,
        catalog_id,
        actor,
        "renew",
        idempotency_key,
        &payload,
    )
    .await?
    {
        return Ok(previous);
    }
    recover(&mut tx, catalog_id, now).await?;
    let current_state: Option<String> =
        sqlx::query_scalar("SELECT outcome FROM maintenance_work WHERE catalog_id=$1 AND id=$2")
            .bind(catalog_id)
            .bind(work_id)
            .fetch_one(&mut tx)
            .await?;
    let expiry: DateTime<Utc> = row.try_get("lease_expires_at")?;
    let deadline: DateTime<Utc> = row.try_get("deadline")?;
    if current_state.is_some()
        || row.try_get::<String, _>("state")? != "running"
        || now >= expiry
        || now >= deadline
    {
        watch.commit(tx, None).await?;
        return Err(refused("maintenance lease has expired or ended"));
    }
    let current: Option<i32> = sqlx::query_scalar(
        "SELECT revision FROM documents WHERE catalog_id=$1 AND path=$2 AND deleted_at IS NULL FOR SHARE",
    )
    .bind(catalog_id)
    .bind(row.try_get::<String, _>("path")?)
    .fetch_optional(&mut tx)
    .await?;
    if current != Some(row.try_get("revision")?) {
        sqlx::query("UPDATE maintenance_work SET outcome='superseded', reason='source_changed', ended_at=$3 WHERE catalog_id=$1 AND id=$2 AND outcome IS NULL")
            .bind(catalog_id).bind(work_id).bind(now).execute(&mut tx).await?;
        let run_id: String = row.try_get("run_id")?;
        sqlx::query("UPDATE maintenance_runs SET state='completed', ended_at=$3 WHERE catalog_id=$1 AND id=$2 AND state='running' AND NOT EXISTS (SELECT 1 FROM maintenance_work WHERE catalog_id=$1 AND run_id=$2 AND outcome IS NULL)")
            .bind(catalog_id).bind(&run_id).bind(now).execute(&mut tx).await?;
        watch.commit(tx, None).await?;
        return Err(refused("maintenance source changed"));
    }
    let renewed = lease_end(now, deadline);
    sqlx::query("UPDATE maintenance_work SET lease_expires_at=$3 WHERE catalog_id=$1 AND id=$2")
        .bind(catalog_id)
        .bind(work_id)
        .bind(renewed)
        .execute(&mut tx)
        .await?;
    let lanes: Vec<String> = row.try_get("lanes")?;
    let result = Lease {
        run_id: row.try_get("run_id")?,
        work_id: work_id.into(),
        token: token.into(),
        pin: crate::maintenance::types::RevisionPin {
            path: row.try_get("path")?,
            revision: row.try_get("revision")?,
        },
        reasons: lanes
            .iter()
            .map(|v| {
                if v == "changed" {
                    Lane::Changed
                } else {
                    Lane::Aging
                }
            })
            .collect(),
        expires_at: renewed.to_rfc3339(),
    };
    receipt(
        &mut tx,
        catalog_id,
        actor,
        "renew",
        idempotency_key,
        &payload,
        &result,
    )
    .await?;
    watch.commit(tx, None).await?;
    Ok(result)
}

/// Closes a run or acknowledges its automatic completion without changing history.
///
/// A failure close acknowledges any already-terminal run without changing its
/// state, time, reason, or work. Completed acknowledgments remain supported.
/// Ownership is checked before replay; acknowledgments record an idempotent receipt.
///
/// # Errors
/// Refuses foreign runs without operator permission, incomplete completion, or invalid state.
#[allow(clippy::too_many_arguments)]
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "runs.close", catalog_id = catalog_id))]
pub async fn close(
    db: &CatalogDb,
    catalog_id: i64,
    actor: &Actor,
    run_id: &str,
    desired: RunState,
    rationale: &str,
    may_close_others: bool,
    idempotency_key: &str,
    now: DateTime<Utc>,
) -> Result<RunSummary, OkfError> {
    validate(actor, idempotency_key)?;
    crate::maintenance::validate::text(rationale)?;
    no_nul(&[run_id])?;
    if run_id.trim().is_empty() || matches!(desired, RunState::Running) {
        return Err(refused("run ID and terminal state are required"));
    }
    let payload = json!({"run_id":run_id,"state":desired,"rationale":rationale,"may_close_others":may_close_others});
    // Read before the store transaction: see `AuditTarget`.
    let target = AuditTarget::read(db, catalog_id).await?;
    let mut tx = db.begin().await?;
    lock(&mut tx, catalog_id, now).await?;
    let watch = RunWatch::open(&mut tx, catalog_id, target).await?;
    let owner: Option<String> = sqlx::query_scalar(
        "SELECT credential_id FROM maintenance_runs WHERE catalog_id=$1 AND id=$2 FOR UPDATE",
    )
    .bind(catalog_id)
    .bind(run_id)
    .fetch_optional(&mut tx)
    .await?;
    let Some(owner) = owner else {
        return Err(refused("no such maintenance run"));
    };
    if owner != actor.key_id && !may_close_others {
        return Err(refused("no such maintenance run"));
    }
    if let Some(previous) = replay(
        &mut tx,
        catalog_id,
        actor,
        "close",
        idempotency_key,
        &payload,
    )
    .await?
    {
        return Ok(previous);
    }
    recover(&mut tx, catalog_id, now).await?;
    let row =
        sqlx::query("SELECT state,deadline FROM maintenance_runs WHERE catalog_id=$1 AND id=$2")
            .bind(catalog_id)
            .bind(run_id)
            .fetch_one(&mut tx)
            .await?;
    let status: String = row.try_get("state")?;
    if status == "running" {
        let remaining: i64 = sqlx::query_scalar("SELECT count(*) FROM maintenance_work WHERE catalog_id=$1 AND run_id=$2 AND outcome IS NULL")
            .bind(catalog_id).bind(run_id).fetch_one(&mut tx).await?;
        if desired == RunState::Completed && remaining > 0 {
            watch.commit(tx, None).await?;
            return Err(refused("cannot complete a run with active work"));
        }
        if remaining > 0 {
            sqlx::query("UPDATE maintenance_work SET outcome='failed', assessment='not_assessed', reason='run_closed', ended_at=$3 WHERE catalog_id=$1 AND run_id=$2 AND outcome IS NULL")
                .bind(catalog_id).bind(run_id).bind(now).execute(&mut tx).await?;
        }
        let target = match desired {
            RunState::Completed => "completed",
            RunState::Failed => "failed",
            RunState::Cancelled => "cancelled",
            RunState::Running => unreachable!(),
        };
        sqlx::query("UPDATE maintenance_runs SET state=$3, ended_at=$4, end_reason=$5 WHERE catalog_id=$1 AND id=$2")
            .bind(catalog_id).bind(run_id).bind(target).bind(now).bind(rationale).execute(&mut tx).await?;
    } else if !(desired == RunState::Failed
        || status == "completed" && desired == RunState::Completed)
        && (status != "failed" || now < row.try_get::<DateTime<Utc>, _>("deadline")?)
    {
        watch.commit(tx, None).await?;
        return Err(refused("maintenance run already ended"));
    }
    let result = summary(&mut tx, catalog_id, run_id).await?;
    receipt(
        &mut tx,
        catalog_id,
        actor,
        "close",
        idempotency_key,
        &payload,
        &result,
    )
    .await?;
    watch.commit(tx, None).await?;
    Ok(result)
}
