//! `/api/v1/attachments/purge` (plan Task 15, spec Decision 23): the
//! operator's purge of one digest for a legal request, over HTTP, with the
//! same `attachments::admin_purge` functions as `okf-mcp attachments purge`.
//!
//! Access, in this order:
//! - the key must be admin and reach every catalog (403 otherwise): the purge
//!   crosses every catalog and store;
//! - the key's own user must be an admin user (403 otherwise, and for a key
//!   with no user), read from the user cache here and again under the
//!   user's lock when the request is recorded, so a demotion committed
//!   meanwhile is refused too;
//! - a provisioner is refused by the provisioner gate before the handler.
//!
//! A refused request writes nothing. A reason is required (1 to 500
//! characters). `GET .../{id}` reports a request's progress, under the same
//! access.

use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Extension, Json, Router};
use serde::Deserialize;
use uuid::Uuid;

use crate::app::App;
use crate::attachments::admin_purge::{self, Aim, Ask, Outcome};
use crate::attachments::manifest::Digest;
use crate::auth::Principal;
use crate::error::OkfError;
use crate::http::api::require_every_catalog;
use crate::http::AppError;
use crate::store::attachment_purges::{self, Progress};
use crate::store::audit::AuditActor;

/// This area's routes.
#[cfg_attr(
    dylint_lib = "hyp_tracing",
    allow(
        uninstrumented_fn,
        reason = "router builder: runs once at startup, outside any request, so a span would be an orphan root"
    )
)]
pub(crate) fn routes() -> Router<Arc<App>> {
    Router::new()
        .route("/attachments/purge", post(purge))
        .route("/attachments/purge/{id}", get(status))
}

/// The body of `POST /attachments/purge`: a digest, or a catalog and a path.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PurgeBody {
    /// Why (a legal reference).
    reason: String,
    /// The bytes' SHA-256, 64 lowercase hex characters: every catalog.
    sha256: Option<String>,
    /// With `path`: only this catalog's attachment.
    catalog: Option<String>,
    /// The attachment's path in `catalog`.
    path: Option<String>,
}

/// Refuses all but an admin key that reaches every catalog whose user is an
/// admin user right now, and every caller while attachments are off (the
/// routes then do not exist, as the attachment read route's 404).
///
/// # Errors
/// [`OkfError::NotFound`] while `[attachments]` is absent or disabled;
/// [`OkfError::Forbidden`].
#[tracing::instrument(level = "debug", skip_all)]
fn require_staff_key(app: &App, principal: &Principal) -> Result<(), OkfError> {
    if !app.config().attachments.enabled {
        return Err(OkfError::NotFound {
            path: "attachments/purge".to_string(),
        });
    }
    require_every_catalog(principal)?;
    let staff = principal
        .facts
        .user
        .as_deref()
        .is_some_and(|user| user.is_admin);
    if staff {
        Ok(())
    } else {
        Err(OkfError::Forbidden {
            reason: "only operator staff (an admin user's key) purge attachments".to_string(),
        })
    }
}

/// `POST /attachments/purge`: purges a digest, or one catalog's attachment,
/// across every store, tells the owners and records it.
///
/// # Returns
/// 200 with the outcome when every step finished, 202 when some are left for
/// housekeeping (a store that was down, say).
///
/// # Errors
/// 404 while attachments are disabled; 403 for a key that is not an admin key reaching every catalog or whose
/// user is not an admin user; 422 for a bad or missing reason; 400 for a
/// body that names neither a digest nor a catalog with a path (or both), or
/// a malformed digest or path; 404 for an unknown catalog or attachment;
/// 503 for a store that cannot be read; 500 for a database failure.
#[tracing::instrument(level = "debug", skip_all)]
async fn purge(
    State(app): State<Arc<App>>,
    Extension(principal): Extension<Arc<Principal>>,
    actor: AuditActor,
    Json(body): Json<PurgeBody>,
) -> Result<(StatusCode, Json<Outcome>), AppError> {
    require_staff_key(&app, &principal)?;
    let aim = match (
        body.sha256.as_deref(),
        body.catalog.as_deref(),
        body.path.as_deref(),
    ) {
        (Some(text), None, None) => {
            Aim::Digest(Digest::parse(text).map_err(|_| OkfError::Shape {
                path: "sha256".to_string(),
                key: "sha256".to_string(),
            })?)
        }
        (None, Some(catalog), Some(path)) => Aim::Path { catalog, path },
        _ => {
            return Err(OkfError::InvalidPath {
                path: "body".to_string(),
                reason: "give either `sha256`, or `catalog` with `path`".to_string(),
            }
            .into())
        }
    };
    let ask = Ask {
        reason: &body.reason,
        aim,
    };
    let outcome = Box::pin(admin_purge::start(&app, &actor, ask)).await?;
    let status = if outcome.progress.completed {
        StatusCode::OK
    } else {
        StatusCode::ACCEPTED
    };
    Ok((status, Json(outcome)))
}

/// `GET /attachments/purge/{id}`: a request's progress.
///
/// # Errors
/// 403 as for `POST`; 404 for an unknown id; 400 for a malformed id; 500 for
/// a database failure.
#[tracing::instrument(level = "debug", skip_all)]
async fn status(
    State(app): State<Arc<App>>,
    Extension(principal): Extension<Arc<Principal>>,
    Path(id): Path<Uuid>,
) -> Result<Json<Progress>, AppError> {
    require_staff_key(&app, &principal)?;
    let progress = attachment_purges::progress(app.accounts().executor(), id)
        .await?
        .ok_or_else(|| OkfError::NotFound {
            path: format!("admin purge {id}"),
        })?;
    Ok(Json(progress))
}
