//! The account side of an admin attachment purge (attachments plan Task 15,
//! spec Decision 23): the durable request that bridges the two databases.
//!
//! A purge commits in a catalog store (its tombstones, its receipt and its
//! `catalog.attachment_purged` entry), while the account audit entry
//! (`attachment.admin_purged`) and the owners' mail commit here. A crash
//! between the two would lose the notice for good: a retry finds a catalog
//! through its `attachment_blobs` row, which the purge deletes. So the
//! request is written first ([`create`]), and each step is a column that
//! housekeeping resumes from:
//!
//! 1. `attachment_admin_purge_stores.discovered_at`: the store was searched
//!    and its catalogs are targets;
//! 2. `attachment_admin_purge_targets.purged_at`: the catalog's receipt
//!    exists ([`mark_purged`]);
//! 3. `attachment_admin_purge_targets.notified_at`: the audit entry is written
//!    and the mail queued, in one transaction ([`notify_target`]);
//! 4. `attachment_admin_purges.completed_at`: every store is discovered and
//!    every target notified ([`finish_if_done`]).
//!
//! Lock order, as everywhere (`tools/agentic/lessons.md`): the user rows
//! first ([`audit::lock_people`]: the actor and a personal owner team's
//! person), then the request's own rows, which no other writer takes together
//! with anything else. The notice takes its target row `FOR UPDATE` after the
//! people, so two resumptions of one request send one notice.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use crate::attachments::manifest::Digest;
use crate::attachments::purge::{audit_details, PurgeReport};
use crate::clock::format_timestamp;
use crate::error::OkfError;
use crate::mail::templates::{Template, MAIL_PATHS};
use crate::store::audit::{
    self, Action, AuditActor, Entry, People, Source, Target as AuditTarget, Via,
};
use crate::store::owner_notices;
use crate::store::settings::Brand;
use crate::store::unlocks::require_staff;
use crate::stores::StoreName;

/// The longest reason, in characters (the schema checks it too).
pub const MAX_REASON_CHARS: usize = 500;

/// What a request purges, and where it looks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Scope {
    /// One digest across the server: each listed store is searched.
    Digest {
        /// Every store to search.
        stores: Vec<StoreName>,
    },
    /// One catalog's digest, resolved from a path before the request is
    /// written; resumption never reads the path again.
    Path {
        /// The catalog's id.
        catalog_id: i64,
        /// The catalog's store.
        store: StoreName,
        /// The path as asked (`/`-prefixed), kept for the status only.
        path: String,
    },
}

/// A request to record.
#[derive(Debug, Clone)]
pub struct NewRequest<'a> {
    /// A fresh id.
    pub id: Uuid,
    /// Who asks.
    pub actor: &'a AuditActor,
    /// Why, checked by [`check_reason`].
    pub reason: &'a str,
    /// The bytes to purge.
    pub digest: Digest,
    /// Where.
    pub scope: Scope,
}

/// A stored request.
#[derive(Debug, Clone)]
pub struct Request {
    /// Its id, which the catalog receipts are keyed by.
    pub id: Uuid,
    /// Who asked, as the resumed audit entry names them.
    pub actor: AuditActor,
    /// Why.
    pub reason: String,
    /// The bytes to purge.
    pub digest: Digest,
    /// The catalog of a request by path.
    pub catalog_id: Option<i64>,
    /// The path of a request by path (`/`-prefixed).
    pub path: Option<String>,
    /// When it was made.
    pub created_at: DateTime<Utc>,
    /// When every step finished.
    pub completed_at: Option<DateTime<Utc>>,
}

/// One catalog a request purges.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetRow {
    /// The catalog's id.
    pub catalog_id: i64,
    /// Its store.
    pub store: StoreName,
    /// Whether its receipt exists.
    pub purged: bool,
    /// Whether its notice was written.
    pub notified: bool,
}

/// The actor as the request row keeps it: what an audit entry needs, and no
/// secret (a key id, a user id and a label). The client address is not kept.
#[derive(Debug, Serialize, Deserialize)]
struct StoredActor {
    source: String,
    credential: Option<String>,
    user_id: Option<String>,
    label: String,
    via: String,
    operator: bool,
    provisioner: bool,
}

impl StoredActor {
    /// The stored form of `actor`.
    ///
    /// # Arguments
    /// * `actor` - who asks.
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(uninstrumented_fn, reason = "maps a value, no I/O")
    )]
    fn of(actor: &AuditActor) -> Self {
        Self {
            source: actor.source.as_str().to_string(),
            credential: actor.credential.clone(),
            user_id: actor.user_id.clone(),
            label: actor.label.clone(),
            via: match actor.via {
                Via::Session => "session",
                Via::Key => "key",
                Via::Grant => "grant",
                Via::Cli => "cli",
                Via::System => "system",
            }
            .to_string(),
            operator: actor.operator,
            provisioner: actor.provisioner,
        }
    }

    /// The actor back, or `None` for a spelling this release does not know.
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(uninstrumented_fn, reason = "maps a value, no I/O")
    )]
    fn into_actor(self) -> Option<AuditActor> {
        let source = match self.source.as_str() {
            "cli" => Source::Cli,
            "api" => Source::Api,
            "console" => Source::Console,
            "system" => Source::System,
            _ => return None,
        };
        let via = match self.via.as_str() {
            "session" => Via::Session,
            "key" => Via::Key,
            "grant" => Via::Grant,
            "cli" => Via::Cli,
            "system" => Via::System,
            _ => return None,
        };
        Some(AuditActor {
            source,
            credential: self.credential,
            user_id: self.user_id,
            label: self.label,
            via,
            operator: self.operator,
            provisioner: self.provisioner,
            ip: None,
        })
    }
}

/// Checks a reason: 1 to [`MAX_REASON_CHARS`] characters, no control
/// character.
///
/// # Arguments
/// * `reason` - what the caller wrote.
///
/// # Returns
/// The reason, trimmed.
///
/// # Errors
/// [`OkfError::LimitExceeded`] for a blank, over-long or control-character
/// reason.
#[tracing::instrument(level = "trace", skip_all)]
pub fn check_reason(reason: &str) -> Result<&str, OkfError> {
    let reason = reason.trim();
    // `chars().count()`: characters, not bytes (`len()` counts UTF-8 bytes).
    let length = reason.chars().count();
    if length == 0 || length > MAX_REASON_CHARS || reason.chars().any(char::is_control) {
        return Err(OkfError::LimitExceeded {
            limit: "reason",
            reason: format!(
                "an admin purge needs a reason of 1 to {MAX_REASON_CHARS} characters with no \
                 control characters (a legal reference, say)"
            ),
        });
    }
    Ok(reason)
}

/// Refuses an actor that is not operator staff: the command line (which has
/// no user), or a credential whose user is an admin user right now. Call it
/// after [`audit::lock_people`], which holds the actor's row, so a demotion
/// committed meanwhile is seen and none can start before the commit.
///
/// # Arguments
/// * `conn` - the request's transaction.
/// * `actor` - who asks.
///
/// # Errors
/// [`OkfError::Forbidden`] for a provisioner, a credential with no user, a
/// user who is not an admin (or no longer one), or the system;
/// [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "attachment_purges.require_staff"))]
pub async fn require_operator(conn: &mut PgConnection, actor: &AuditActor) -> Result<(), OkfError> {
    if actor.provisioner {
        return Err(OkfError::Forbidden {
            reason: "a provisioner cannot purge attachments".to_string(),
        });
    }
    match (actor.source, actor.user_id.as_deref()) {
        // The command line acts as the operator, with no user.
        (Source::Cli, None) => Ok(()),
        (_, Some(_)) if actor.source != Source::System => require_staff(conn, actor).await,
        _ => Err(OkfError::Forbidden {
            reason: "an admin purge needs an admin user's credential".to_string(),
        }),
    }
}

/// Records a request, in one account transaction: the request row, a row per
/// store to search, and (for a path) its one target, already discovered.
///
/// # Arguments
/// * `pool` - the account database.
/// * `new` - the request.
/// * `now` - the server clock.
///
/// # Errors
/// [`OkfError::LimitExceeded`] for a bad reason; [`OkfError::Forbidden`] for
/// an actor that is not operator staff ([`require_operator`]), checked under
/// the user's lock; [`OkfError::Database`]. Nothing is written on an error.
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "attachment_purges.create"))]
pub async fn create(
    pool: &PgPool,
    new: &NewRequest<'_>,
    now: DateTime<Utc>,
) -> Result<(), OkfError> {
    let reason = check_reason(new.reason)?;
    let mut tx = pool.begin().await?;
    // Users first: the actor's row is held until the commit.
    audit::lock_people(&mut tx, new.actor, &People::default()).await?;
    require_operator(&mut tx, new.actor).await?;
    let actor =
        serde_json::to_value(StoredActor::of(new.actor)).map_err(|error| OkfError::Refused {
            reason: format!("the actor does not serialize: {error}"),
        })?;
    let (catalog_id, path) = match &new.scope {
        Scope::Digest { .. } => (None, None),
        Scope::Path {
            catalog_id, path, ..
        } => (Some(*catalog_id), Some(path.as_str())),
    };
    sqlx::query(
        "INSERT INTO attachment_admin_purges \
             (id, actor, reason, sha256, catalog_id, path, created_at) \
         VALUES ($1, $2, $3, $4, $5, $6, $7)",
    )
    .bind(new.id)
    .bind(actor)
    .bind(reason)
    .bind(new.digest.as_bytes().as_slice())
    .bind(catalog_id)
    .bind(path)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    match &new.scope {
        Scope::Digest { stores } => {
            let names: Vec<&str> = stores.iter().map(StoreName::as_str).collect();
            sqlx::query(
                "INSERT INTO attachment_admin_purge_stores (purge_id, store) \
                 SELECT $1, unnest($2::text[])",
            )
            .bind(new.id)
            .bind(&names)
            .execute(&mut *tx)
            .await?;
        }
        Scope::Path {
            catalog_id, store, ..
        } => {
            sqlx::query(
                "INSERT INTO attachment_admin_purge_stores (purge_id, store, discovered_at) \
                 VALUES ($1, $2, $3)",
            )
            .bind(new.id)
            .bind(store.as_str())
            .bind(now)
            .execute(&mut *tx)
            .await?;
            sqlx::query(
                "INSERT INTO attachment_admin_purge_targets (purge_id, catalog_id, store) \
                 VALUES ($1, $2, $3)",
            )
            .bind(new.id)
            .bind(catalog_id)
            .bind(store.as_str())
            .execute(&mut *tx)
            .await?;
        }
    }
    tx.commit().await?;
    Ok(())
}

/// A request, by id.
///
/// # Arguments
/// * `pool` - the account database.
/// * `id` - the request.
///
/// # Returns
/// The request, or `None` for an unknown id.
///
/// # Errors
/// [`OkfError::Database`], or [`OkfError::Refused`] when the stored actor or
/// digest is one this release cannot read.
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "attachment_purges.find"))]
pub async fn find(pool: &PgPool, id: Uuid) -> Result<Option<Request>, OkfError> {
    type Columns = (
        serde_json::Value,
        String,
        Vec<u8>,
        Option<i64>,
        Option<String>,
        DateTime<Utc>,
        Option<DateTime<Utc>>,
    );
    let row: Option<Columns> = sqlx::query_as(
        "SELECT actor, reason, sha256, catalog_id, path, created_at, completed_at \
         FROM attachment_admin_purges WHERE id = $1",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?;
    let unreadable = |what: &str| OkfError::Refused {
        reason: format!("the stored purge request {id} has an unreadable {what}"),
    };
    row.map(
        |(actor, reason, sha256, catalog_id, path, created_at, completed_at)| {
            let actor: StoredActor =
                serde_json::from_value(actor).map_err(|_| unreadable("actor"))?;
            let bytes: [u8; 32] = sha256.try_into().map_err(|_| unreadable("digest"))?;
            Ok(Request {
                id,
                actor: actor.into_actor().ok_or_else(|| unreadable("actor"))?,
                reason,
                digest: Digest::from_bytes(bytes),
                catalog_id,
                path,
                created_at,
                completed_at,
            })
        },
    )
    .transpose()
}

/// The stores of a request that are not yet searched.
///
/// # Arguments
/// * `pool` - the account database.
/// * `id` - the request.
///
/// # Returns
/// Their names, in name order (a name this release cannot parse is skipped).
///
/// # Errors
/// [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "attachment_purges.pending_stores"))]
pub async fn pending_stores(pool: &PgPool, id: Uuid) -> Result<Vec<StoreName>, OkfError> {
    let names: Vec<String> = sqlx::query_scalar(
        "SELECT store FROM attachment_admin_purge_stores \
         WHERE purge_id = $1 AND discovered_at IS NULL ORDER BY store",
    )
    .bind(id)
    .fetch_all(pool)
    .await?;
    Ok(names
        .iter()
        .filter_map(|name| StoreName::parse(name).ok())
        .collect())
}

/// Records one store's discovery: the store's `discovered_at` and a target
/// per catalog that holds the digest, in one transaction. Only the run that
/// wins the store's transition records targets; a later run with another
/// result changes nothing.
///
/// # Arguments
/// * `pool` - the account database.
/// * `id` - the request.
/// * `store` - the searched store.
/// * `catalogs` - the ids of the catalogs holding the digest in either
///   inventory.
/// * `now` - the server clock.
///
/// # Errors
/// [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "attachment_purges.record_discovery"))]
pub async fn record_discovery(
    pool: &PgPool,
    id: Uuid,
    store: &StoreName,
    catalogs: &[i64],
    now: DateTime<Utc>,
) -> Result<(), OkfError> {
    let mut tx = pool.begin().await?;
    // Claim the store's undiscovered-to-discovered transition first. A run
    // that read the store as pending while another committed its result
    // waits here on that row, then finds it discovered and records nothing:
    // targets are never added to a store (or a request) already finished.
    let won = sqlx::query(
        "UPDATE attachment_admin_purge_stores SET discovered_at = $3 \
         WHERE purge_id = $1 AND store = $2 AND discovered_at IS NULL",
    )
    .bind(id)
    .bind(store.as_str())
    .bind(now)
    .execute(&mut *tx)
    .await?
    .rows_affected()
        == 1;
    if won {
        sqlx::query(
            "INSERT INTO attachment_admin_purge_targets (purge_id, catalog_id, store) \
             SELECT $1, unnest($2::bigint[]), $3 ON CONFLICT DO NOTHING",
        )
        .bind(id)
        .bind(catalogs)
        .bind(store.as_str())
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

/// A page of a request's targets, in catalog-id order.
///
/// # Arguments
/// * `pool` - the account database.
/// * `id` - the request.
/// * `after` - the last catalog id of the previous page (`i64::MIN` first).
/// * `limit` - the page size.
///
/// # Returns
/// The next targets.
///
/// # Errors
/// [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "attachment_purges.targets"))]
pub async fn targets(
    pool: &PgPool,
    id: Uuid,
    after: i64,
    limit: i64,
) -> Result<Vec<TargetRow>, OkfError> {
    let rows: Vec<(i64, String, bool, bool)> = sqlx::query_as(
        "SELECT catalog_id, store, purged_at IS NOT NULL, notified_at IS NOT NULL \
         FROM attachment_admin_purge_targets \
         WHERE purge_id = $1 AND catalog_id > $2 ORDER BY catalog_id LIMIT $3",
    )
    .bind(id)
    .bind(after)
    .bind(limit)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .filter_map(|(catalog_id, store, purged, notified)| {
            Some(TargetRow {
                catalog_id,
                store: StoreName::parse(&store).ok()?,
                purged,
                notified,
            })
        })
        .collect())
}

/// Marks a target purged (its receipt exists in its store).
///
/// # Arguments
/// * `pool` - the account database.
/// * `id` - the request.
/// * `catalog_id` - the target.
/// * `now` - the server clock.
///
/// # Errors
/// [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "attachment_purges.mark_purged"))]
pub async fn mark_purged(
    pool: &PgPool,
    id: Uuid,
    catalog_id: i64,
    now: DateTime<Utc>,
) -> Result<(), OkfError> {
    sqlx::query(
        "UPDATE attachment_admin_purge_targets SET purged_at = $3 \
         WHERE purge_id = $1 AND catalog_id = $2 AND purged_at IS NULL",
    )
    .bind(id)
    .bind(catalog_id)
    .bind(now)
    .execute(pool)
    .await?;
    Ok(())
}

/// Closes a target whose catalog no longer exists: there is nothing left to
/// purge in it and nobody to tell, so both of its steps are done.
///
/// # Arguments
/// * `pool` - the account database.
/// * `id` - the request.
/// * `catalog_id` - the target.
/// * `now` - the server clock.
///
/// # Errors
/// [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "attachment_purges.mark_gone"))]
pub async fn mark_gone(
    pool: &PgPool,
    id: Uuid,
    catalog_id: i64,
    now: DateTime<Utc>,
) -> Result<(), OkfError> {
    let mut tx = pool.begin().await?;
    sqlx::query(
        "UPDATE attachment_admin_purge_targets \
         SET purged_at = COALESCE(purged_at, $3), notified_at = COALESCE(notified_at, $3) \
         WHERE purge_id = $1 AND catalog_id = $2",
    )
    .bind(id)
    .bind(catalog_id)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    finish_if_done(&mut tx, id, now).await?;
    tx.commit().await?;
    Ok(())
}

/// Completes the request when every store is discovered and every target is
/// notified. A store down during discovery keeps it open.
///
/// # Arguments
/// * `conn` - the account database (a transaction or a connection).
/// * `id` - the request.
/// * `now` - the server clock.
///
/// # Returns
/// Whether the request is complete now (this call or an earlier one).
///
/// # Errors
/// [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "attachment_purges.finish_if_done"))]
pub async fn finish_if_done(
    conn: &mut PgConnection,
    id: Uuid,
    now: DateTime<Utc>,
) -> Result<bool, OkfError> {
    sqlx::query(
        "UPDATE attachment_admin_purges SET completed_at = $2 \
         WHERE id = $1 AND completed_at IS NULL \
           AND NOT EXISTS (SELECT 1 FROM attachment_admin_purge_stores \
                           WHERE purge_id = $1 AND discovered_at IS NULL) \
           AND NOT EXISTS (SELECT 1 FROM attachment_admin_purge_targets \
                           WHERE purge_id = $1 AND notified_at IS NULL)",
    )
    .bind(id)
    .bind(now)
    .execute(&mut *conn)
    .await?;
    let done: Option<bool> = sqlx::query_scalar(
        "SELECT completed_at IS NOT NULL FROM attachment_admin_purges WHERE id = $1",
    )
    .bind(id)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(done.unwrap_or(false))
}

/// Claims the open requests made before `before` that no pass holds, the
/// least recently attempted first, up to `limit`, and stamps them as attempted
/// at `now`: what the resumption task picks up. The stamp is a lease: a
/// request attempted within `lease` of `now` is not claimed again, by this
/// replica or another. The caller drives each claimed request for less than
/// `lease` (see `admin_purge::RESUME_BUDGET`), so within that budget one
/// worker drives it; past it the work is dropped and every step is
/// idempotent. A request that stays open is retried
/// once its lease runs out, behind the others, so a batch's worth of stuck
/// requests cannot starve a later one. Rows another claim has locked meanwhile
/// are skipped.
///
/// # Arguments
/// * `pool` - the account database.
/// * `before` - only requests created before this.
/// * `now` - the server clock, stored as the attempt time.
/// * `lease` - how long an attempt holds its request.
/// * `limit` - at most this many.
///
/// # Returns
/// Their ids.
///
/// # Errors
/// [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "attachment_purges.claim_open"))]
pub async fn claim_open(
    pool: &PgPool,
    before: DateTime<Utc>,
    now: DateTime<Utc>,
    lease: chrono::TimeDelta,
    limit: i64,
) -> Result<Vec<Uuid>, OkfError> {
    Ok(sqlx::query_scalar(
        "UPDATE attachment_admin_purges SET last_attempt_at = $2 WHERE id IN ( \
             SELECT id FROM attachment_admin_purges \
             WHERE completed_at IS NULL AND created_at < $1 \
               AND (last_attempt_at IS NULL OR last_attempt_at <= $3) \
             ORDER BY last_attempt_at NULLS FIRST, created_at, id \
             LIMIT $4 FOR UPDATE SKIP LOCKED) RETURNING id",
    )
    .bind(before)
    .bind(now)
    .bind(now - lease)
    .bind(limit)
    .fetch_all(pool)
    .await?)
}

/// Whether the cleanup of a deleted catalog is still owed: its registry row
/// is still there (marked deleted), or its `store_cleanups` row is. Both go
/// only after the cleanup has removed the attachment objects and the data on
/// its store, so `false` means the bytes are gone (or the catalog never was).
///
/// # Arguments
/// * `pool` - the account database.
/// * `catalog_id` - the catalog.
///
/// # Errors
/// [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "attachment_purges.cleanup_owed"))]
pub async fn cleanup_owed(pool: &PgPool, catalog_id: i64) -> Result<bool, OkfError> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM catalogs WHERE id = $1) \
             OR EXISTS (SELECT 1 FROM store_cleanups WHERE kind = 'catalog' AND subject = $2)",
    )
    .bind(catalog_id)
    .bind(catalog_id.to_string())
    .fetch_one(pool)
    .await?)
}

/// What the notice of one target says, besides the report.
#[derive(Debug, Clone, Copy)]
pub struct NoticeContext<'a> {
    /// The request.
    pub request: &'a Request,
    /// The target.
    pub target: &'a TargetRow,
    /// The server clock.
    pub now: DateTime<Utc>,
    /// The config's branding defaults.
    pub brand: &'a Brand,
}

/// Writes the account audit entry and queues the owners' mail for one target,
/// once: in one transaction that takes the target row `FOR UPDATE`, skips a
/// target already notified, and sets `notified_at`. Retrying, resuming or two
/// replicas at once never send a second notice.
///
/// # Arguments
/// * `pool` - the account database.
/// * `context` - the request, the target, the clock and the branding.
/// * `report` - the catalog's receipt, or `None` when the catalog and its
///   receipt are gone (then the target is closed with no entry and no mail).
///
/// # Returns
/// Whether this call wrote the notice (`false` when one existed).
///
/// # Errors
/// [`OkfError::Database`], or a failed mail insert; nothing is written then.
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "attachment_purges.notify_target"))]
pub async fn notify_target(
    pool: &PgPool,
    context: &NoticeContext<'_>,
    report: Option<&PurgeReport>,
) -> Result<bool, OkfError> {
    audit::restart_on_owner_move(|| notify_once(pool, context, report)).await
}

/// One attempt of [`notify_target`] (restarted when the catalog changed owner
/// after its people were locked, issue #421).
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "attachment_purges.notify_once"))]
async fn notify_once(
    pool: &PgPool,
    context: &NoticeContext<'_>,
    report: Option<&PurgeReport>,
) -> Result<bool, OkfError> {
    let NoticeContext {
        request,
        target,
        now,
        brand,
    } = *context;
    let mut tx = pool.begin().await?;
    let name = report.map(|report| report.catalog.as_str());
    let people = People {
        catalogs: name.as_slice(),
        ..People::default()
    };
    // Users first (the actor, a personal owner team's person).
    audit::lock_people(&mut tx, &request.actor, &people).await?;
    let notified: Option<bool> = sqlx::query_scalar(
        "SELECT notified_at IS NOT NULL FROM attachment_admin_purge_targets \
         WHERE purge_id = $1 AND catalog_id = $2 FOR UPDATE",
    )
    .bind(request.id)
    .bind(target.catalog_id)
    .fetch_optional(&mut *tx)
    .await?;
    if notified != Some(false) {
        return Ok(false);
    }
    if let (Some(report), Some(name)) = (report, name) {
        let teams = audit::catalog_teams(&mut tx, target.catalog_id).await?;
        let mut details = audit_details(report, &request.digest, Some(&request.reason));
        details["request"] = serde_json::Value::from(request.id.to_string());
        audit::record(
            &mut tx,
            &request.actor,
            &Entry {
                action: Action::AttachmentAdminPurged,
                target: AuditTarget::Catalog(name),
                person: None,
                teams: &teams,
                details,
            },
            now,
        )
        .await?;
        let listed: Vec<String> = report
            .paths
            .iter()
            .take(MAIL_PATHS)
            .map(|path| path.path.clone())
            .collect();
        owner_notices::notify_owners(&mut tx, target.catalog_id, now, brand, |catalog| {
            Template::AttachmentsPurged {
                catalog,
                paths: listed,
                path_count: report.path_count,
                at: format_timestamp(now),
                reason: request.reason.clone(),
            }
        })
        .await?;
    }
    sqlx::query(
        "UPDATE attachment_admin_purge_targets SET notified_at = $3 \
         WHERE purge_id = $1 AND catalog_id = $2",
    )
    .bind(request.id)
    .bind(target.catalog_id)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    finish_if_done(&mut tx, request.id, now).await?;
    tx.commit().await?;
    Ok(true)
}

/// A request's progress, for `purge-status` and the reply.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Progress {
    /// The request id.
    pub id: Uuid,
    /// Whether every step finished.
    pub completed: bool,
    /// The stores not yet searched.
    pub pending_stores: Vec<String>,
    /// How many catalogs the request targets so far.
    pub targets: u64,
    /// How many of them are purged.
    pub purged: u64,
    /// How many of them have their notice.
    pub notified: u64,
    /// The first catalogs still to purge or notify (at most 100): the catalog's
    /// id and store, and what is missing.
    pub unfinished: Vec<UnfinishedTarget>,
}

/// A target with a step still to do.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UnfinishedTarget {
    /// The catalog's id.
    pub catalog_id: i64,
    /// Its store.
    pub store: String,
    /// Whether the purge is still to run.
    pub purge_pending: bool,
    /// Whether the notice is still to be written.
    pub notice_pending: bool,
}

/// How many unfinished targets [`progress`] lists.
const UNFINISHED_LISTED: i64 = 100;

/// A request's progress, from the account database alone.
///
/// # Arguments
/// * `pool` - the account database.
/// * `id` - the request.
///
/// # Returns
/// The progress, or `None` for an unknown id.
///
/// # Errors
/// [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "attachment_purges.progress"))]
pub async fn progress(pool: &PgPool, id: Uuid) -> Result<Option<Progress>, OkfError> {
    let completed: Option<bool> = sqlx::query_scalar(
        "SELECT completed_at IS NOT NULL FROM attachment_admin_purges WHERE id = $1",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?;
    let Some(completed) = completed else {
        return Ok(None);
    };
    let pending_stores: Vec<String> = sqlx::query_scalar(
        "SELECT store FROM attachment_admin_purge_stores \
         WHERE purge_id = $1 AND discovered_at IS NULL ORDER BY store",
    )
    .bind(id)
    .fetch_all(pool)
    .await?;
    let (targets, purged, notified): (i64, i64, i64) = sqlx::query_as(
        "SELECT count(*), count(purged_at), count(notified_at) \
         FROM attachment_admin_purge_targets WHERE purge_id = $1",
    )
    .bind(id)
    .fetch_one(pool)
    .await?;
    let unfinished: Vec<(i64, String, bool, bool)> = sqlx::query_as(
        "SELECT catalog_id, store, purged_at IS NULL, notified_at IS NULL \
         FROM attachment_admin_purge_targets \
         WHERE purge_id = $1 AND (purged_at IS NULL OR notified_at IS NULL) \
         ORDER BY catalog_id LIMIT $2",
    )
    .bind(id)
    .bind(UNFINISHED_LISTED)
    .fetch_all(pool)
    .await?;
    let count = |value: i64| u64::try_from(value).unwrap_or(0);
    Ok(Some(Progress {
        id,
        completed,
        pending_stores,
        targets: count(targets),
        purged: count(purged),
        notified: count(notified),
        unfinished: unfinished
            .into_iter()
            .map(
                |(catalog_id, store, purge_pending, notice_pending)| UnfinishedTarget {
                    catalog_id,
                    store,
                    purge_pending,
                    notice_pending,
                },
            )
            .collect(),
    }))
}
