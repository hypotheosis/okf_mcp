//! The attachment upload route (plan Task 8): `PUT /attachments/upload/{token}`.
//!
//! The token (minted by the `attach` tool, [`crate::attachments::token`]) is
//! the only credential: the route is `open`, with no bearer key. It checks, in
//! this order and before it reads one byte of the body:
//!
//! 1. the token's signature, purpose and expiry;
//! 2. that the token's user still exists and may still write to the
//!    changeset's catalog, and that the changeset is open and theirs (the
//!    same checks a tool call makes, [`ToolContext::changeset`]);
//! 3. that a declared `Content-Length` is within the grant's cap.
//!
//! The body then streams to the bucket under the server's concurrency cap and
//! `transfer_timeout`; it is never buffered whole. The route carries neither
//! the API's body limit nor the request timeout: the grant's cap and
//! `transfer_timeout` bound it instead.

use std::sync::Arc;

use axum::body::Body;
use axum::extract::{DefaultBodyLimit, Path, Request, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::put;
use axum::{Json, Router};
use futures_util::TryStreamExt;
use serde_json::json;

use crate::app::App;
use crate::attachments::ingest::{self, Source};
use crate::attachments::manifest::AttachmentPath;
use crate::attachments::token::UploadGrant;
use crate::error::OkfError;
use crate::http::AppError;
use crate::mcp::context::{Pinned, ToolContext};
use crate::store::changesets;
use crate::store::keys::Access;

/// How long a client that met the transfer cap is told to wait, in seconds.
const RETRY_AFTER_SECONDS: &str = "5";

/// The upload route. Mount it only when attachments are enabled; without it
/// the path answers as any unknown path does.
///
/// # Returns
/// The router, with no body limit (the grant's cap bounds the body) and no
/// timeout layer (`transfer_timeout` bounds the transfer inside the handler).
#[cfg_attr(
    dylint_lib = "hyp_tracing",
    allow(
        uninstrumented_fn,
        reason = "router builder: runs once at startup, outside any request, so a span would be an orphan root"
    )
)]
pub(crate) fn routes() -> Router<Arc<App>> {
    Router::new().route(
        "/attachments/upload/{token}",
        // `DefaultBodyLimit` only limits extractors such as `Bytes`; the
        // handler reads the body as a stream, and turning the default off
        // keeps a later extractor from adding a surprise 2 MiB cap.
        put(upload).layer(DefaultBodyLimit::disable()),
    )
}

/// The one 401: the same body for a bad token, a lost user and lost access,
/// so a caller cannot tell which check failed.
///
/// # Returns
/// The response.
#[tracing::instrument(level = "trace", skip_all)]
fn rejected() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        Json(json!({
            "error": "InvalidToken",
            "message": "the upload link is invalid, has expired, or no longer grants access",
        })),
    )
        .into_response()
}

/// Answers a refusal from the access checks.
///
/// A closed changeset (409), a database or store outage (500, 503) keep their
/// own answers: they are reached only after access passed, or say nothing
/// about who the caller is. Every other refusal (an unknown changeset, no
/// write access, an unlock needed, a suspended team) is the one 401.
///
/// # Arguments
/// * `error` - what the checks returned.
///
/// # Returns
/// The response.
#[tracing::instrument(level = "debug", skip_all)]
fn refusal(error: OkfError) -> Response {
    let answer = AppError(error);
    match answer.status() {
        StatusCode::CONFLICT
        | StatusCode::SERVICE_UNAVAILABLE
        | StatusCode::INTERNAL_SERVER_ERROR => answer.into_response(),
        _ => rejected(),
    }
}

/// Answers a failed lookup of the grant's catalog: a catalog that is gone is
/// the one 401; any other failure (the database) keeps its own status.
///
/// # Arguments
/// * `error` - what [`ingest::catalog_row`] returned.
///
/// # Returns
/// The response.
#[tracing::instrument(level = "debug", skip_all)]
pub(super) fn catalog_refusal(error: OkfError) -> Response {
    match error {
        OkfError::Refused { .. } => rejected(),
        other => refusal(other),
    }
}

/// Re-checks, as the token's user, that the changeset still accepts a write.
///
/// # Arguments
/// * `app` - the shared state.
/// * `grant` - the verified grant.
///
/// # Returns
/// The call's context and the changeset.
///
/// # Errors
/// The refusal to answer with ([`rejected`], or [`refusal`]'s), boxed because
/// a response is large.
#[tracing::instrument(level = "debug", skip_all)]
async fn recheck(
    app: &Arc<App>,
    grant: &UploadGrant,
) -> Result<(ToolContext, Pinned), Box<Response>> {
    // The principal is built now from the user as they are, so a user who was
    // deleted, demoted or removed from the team since the mint is refused.
    let principal = match app.session_principal(&grant.user).await {
        Ok(Some(principal)) => principal,
        Ok(None) => return Err(Box::new(rejected())),
        Err(error) => return Err(Box::new(refusal(error))),
    };
    let ctx = ToolContext::new(Arc::clone(app), Arc::new(principal), None);
    // A catalog that is gone is as unknown as a bad token; a database error
    // keeps its 503/500, since it says nothing about who the caller is.
    let catalog = ingest::catalog_row(app, grant.catalog_id)
        .await
        .map_err(|error| Box::new(catalog_refusal(error)))?;
    let db = app
        .store_db(&catalog.store)
        .await
        .map_err(|error| Box::new(refusal(error)))?;
    let changeset = changesets::by_id(db.executor(), grant.changeset_id)
        .await
        .map_err(|error| Box::new(refusal(error)))?;
    // A changeset of another catalog is as unknown as a missing one.
    let Some(changeset) = changeset.filter(|row| row.catalog_id == grant.catalog_id) else {
        return Err(Box::new(rejected()));
    };
    let pinned = ctx
        .changeset(&changeset.handle, Access::Write)
        .await
        .map_err(|error| Box::new(refusal(error)))?;
    Ok((ctx, pinned))
}

/// `PUT /attachments/upload/{token}`: stages the request body as the
/// attachment the token names.
///
/// # Arguments
/// * `app` - the shared state.
/// * `token` - the signed upload token from the path.
/// * `request` - the whole request; its body is read last.
///
/// # Returns
/// 201 `{path, sha256, size}`; 401 for any token or access failure (one
/// body); 409 for a changeset that was published or discarded; 413 past the
/// cap or the quota; 400 for text that holds a secret; 503 when the transfer
/// cap is full (with `Retry-After`), the bucket is unreachable, or the
/// transfer ran past `transfer_timeout`.
// A token in the URL is the credential, so nothing here logs the request's
// path: `skip_all` keeps arguments out of the span.
#[tracing::instrument(level = "debug", skip_all)]
async fn upload(
    State(app): State<Arc<App>>,
    Path(token): Path<String>,
    request: Request,
) -> Response {
    let Some(key) = app.attachment_key() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let now = u64::try_from(app.clock().now().timestamp()).unwrap_or(0);
    let Ok(grant) = key.verify_upload(&token, now) else {
        return rejected();
    };
    let (ctx, pinned) = match recheck(&app, &grant).await {
        Ok(checked) => checked,
        Err(response) => return *response,
    };
    if declared_length(&request).is_some_and(|length| length > grant.max) {
        return AppError(OkfError::AttachmentTooLarge { max: grant.max }).into_response();
    }
    // Held until the response is built, so a slow client keeps its slot.
    let Ok(_permit) = Arc::clone(app.transfers()).try_acquire_owned() else {
        return busy();
    };
    let path = match AttachmentPath::new(&grant.concept, grant.name.clone()) {
        Ok(path) => path,
        Err(error) => return AppError(error).into_response(),
    };
    let source = Source::Stream(body_stream(request.into_body()), grant.max);
    let timeout = app.config().attachments.transfer_timeout;
    let staged = tokio::time::timeout(
        timeout,
        Box::pin(ingest::stage(
            &ctx,
            &pinned,
            &path,
            source,
            grant.media_type.as_deref(),
            None,
        )),
    )
    .await;
    match staged {
        Ok(Ok(staged)) => (StatusCode::CREATED, Json(staged)).into_response(),
        Ok(Err(error)) => AppError(error).into_response(),
        // Dropping the unfinished transfer cancels it; its intent row and
        // temporary copy are the sweep's to remove.
        Err(_elapsed) => busy(),
    }
}

/// The request's declared `Content-Length`, if it sent a valid one.
///
/// # Arguments
/// * `request` - the request.
///
/// # Returns
/// The length, or `None`.
#[tracing::instrument(level = "trace", skip_all)]
fn declared_length(request: &Request) -> Option<u64> {
    request
        .headers()
        .get(header::CONTENT_LENGTH)?
        .to_str()
        .ok()?
        .parse()
        .ok()
}

/// The request body as the store's stream type.
///
/// # Arguments
/// * `body` - the request body.
///
/// # Returns
/// A stream of chunks; a client that drops mid-body ends it with an error.
#[tracing::instrument(level = "trace", skip_all)]
fn body_stream(body: Body) -> crate::attachments::store::BodyStream {
    Box::pin(body.into_data_stream().map_err(std::io::Error::other))
}

/// The 503 for a full transfer cap or a transfer that ran out of time.
///
/// # Returns
/// The response, with `Retry-After`.
#[tracing::instrument(level = "trace", skip_all)]
fn busy() -> Response {
    let mut response = (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(json!({
            "error": "Busy",
            "message": "too many uploads are running, or this one took too long; try again shortly",
        })),
    )
        .into_response();
    response.headers_mut().insert(
        header::RETRY_AFTER,
        HeaderValue::from_static(RETRY_AFTER_SECONDS),
    );
    response
}
