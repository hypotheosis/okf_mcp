//! The attachment transfer routes: `PUT /attachments/upload/{token}` (plan
//! Task 8) and `GET /attachments/download/{token}` (plan Task 10).
//!
//! The token (minted by the `attach` and `get_attachment` tools,
//! [`crate::attachments::token`]) is the only credential: the routes are
//! `open`, with no bearer key. The upload route checks, in this order and
//! before it reads one byte of the body:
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
//!
//! The download route verifies its token, then re-checks, as the token's user,
//! that they can still read the catalog, and that the blob row still has the
//! token's incarnation, all before it opens the bucket. It streams the object
//! with headers that keep a stored HTML or SVG file from running in this
//! server's origin: `Content-Disposition: attachment`, `nosniff` and a CSP
//! that allows nothing. A presigned S3 URL never reaches this route: S3
//! redeems it, so a revocation takes up to `DOWNLOAD_LIFETIME` to reach it.

use std::sync::Arc;

use axum::body::Body;
use axum::extract::{DefaultBodyLimit, Path, Request, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, put};
use axum::{Json, Router};
use futures_util::{StreamExt, TryStreamExt};
use serde_json::json;
use tokio::sync::OwnedSemaphorePermit;
use tokio::time::Instant;

use crate::app::App;
use crate::attachments::download::{blob, content_disposition};
use crate::attachments::ingest::{self, BucketHandle, Source};
use crate::attachments::manifest::AttachmentPath;
use crate::attachments::store::{AttachmentError, BodyStream, ObjectKey};
use crate::attachments::token::{DownloadGrant, UploadGrant};
use crate::error::OkfError;
use crate::http::AppError;
use crate::mcp::context::{Pinned, ToolContext};
use crate::store::audit::AccessKind;
use crate::store::changesets;
use crate::store::keys::Access;
use crate::telemetry::subscriber::split_event;

/// How long a client that met the transfer cap is told to wait, in seconds.
const RETRY_AFTER_SECONDS: &str = "5";

/// The transfer routes. Mount them only when attachments are enabled; without
/// them the paths answer as any unknown path does.
///
/// # Returns
/// The router, with no body limit (the grant's cap bounds an upload) and no
/// timeout layer (`transfer_timeout` bounds each transfer inside its handler).
#[cfg_attr(
    dylint_lib = "hyp_tracing",
    allow(
        uninstrumented_fn,
        reason = "router builder: runs once at startup, outside any request, so a span would be an orphan root"
    )
)]
pub(crate) fn routes() -> Router<Arc<App>> {
    Router::new()
        .route(
            "/attachments/upload/{token}",
            // `DefaultBodyLimit` only limits extractors such as `Bytes`; the
            // handler reads the body as a stream, and turning the default off
            // keeps a later extractor from adding a surprise 2 MiB cap.
            put(upload).layer(DefaultBodyLimit::disable()),
        )
        .route("/attachments/download/{token}", get(download))
}

/// The one 401: the same body for a bad token, a lost user and lost access,
/// so a caller cannot tell which check failed. Both routes use it.
///
/// # Returns
/// The response.
#[tracing::instrument(level = "trace", skip_all)]
fn rejected() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        Json(json!({
            "error": "InvalidToken",
            "message": "the link is invalid, has expired, or no longer grants access",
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
            "message": "too many transfers are running, or this one took too long; try again shortly",
        })),
    )
        .into_response();
    response.headers_mut().insert(
        header::RETRY_AFTER,
        HeaderValue::from_static(RETRY_AFTER_SECONDS),
    );
    response
}

/// The `Content-Security-Policy` of a download: nothing may load or run, and
/// the document is sandboxed into an opaque origin, so a stored HTML or SVG
/// file that a browser does render cannot reach this server's cookies or API.
const DOWNLOAD_CSP: &str = "default-src 'none'; sandbox";

/// The media type served when a manifest's type is not a valid header value.
const FALLBACK_MEDIA_TYPE: &str = "application/octet-stream";

/// Re-checks, as the token's user, that they can still read the catalog the
/// token names.
///
/// This is the proxy-mode redemption check. Presigned URLs never come here: S3
/// serves them, so their access check happened when they were minted.
///
/// # Arguments
/// * `app` - the shared state.
/// * `grant` - the verified grant.
///
/// # Returns
/// The catalog's registry row.
///
/// # Errors
/// The refusal to answer with ([`rejected`], or [`refusal`]'s), boxed because
/// a response is large: a deleted user, a catalog that is gone or was
/// replaced under its name, no read access, an unlock needed, a suspended
/// team.
#[tracing::instrument(level = "debug", skip_all)]
async fn recheck_read(
    app: &Arc<App>,
    grant: &DownloadGrant,
) -> Result<crate::store::catalogs::CatalogRow, Box<Response>> {
    // Built now from the user as they are, so a user deleted, demoted or
    // removed from the team since the mint is refused.
    let principal = match app.session_principal(&grant.user).await {
        Ok(Some(principal)) => principal,
        Ok(None) => return Err(Box::new(rejected())),
        Err(error) => return Err(Box::new(refusal(error))),
    };
    let ctx = ToolContext::new(Arc::clone(app), Arc::new(principal), None);
    let catalog = ingest::catalog_row(app, grant.catalog_id)
        .await
        .map_err(|error| Box::new(catalog_refusal(error)))?;
    // The same admission a `get_concept` call gets: reach, level, unlock and
    // suspension, decided by the catalog's row as it is now.
    let state = ctx
        .one(Some(&catalog.name))
        .await
        .map_err(|error| Box::new(refusal(error)))?;
    // A name now held by another catalog is not the catalog the token names.
    if state.id() != grant.catalog_id {
        return Err(Box::new(rejected()));
    }
    ctx.admit(&state, AccessKind::Read)
        .await
        .map_err(|error| Box::new(refusal(error)))?;
    Ok(catalog)
}

/// A response body that streams `stream` and ends the transfer at `deadline`,
/// whether or not the client keeps reading.
///
/// A spawned task owns `permit` and the store's stream and feeds the body
/// through a channel of two chunks. The deadline runs in that task, not in
/// whatever polls the body, so a client that stops reading cannot hold the
/// slot of the server's concurrency cap: the task is stuck on a full channel,
/// the deadline fires, and the permit drops. The same happens when the
/// client goes away (the receiver is dropped and the send fails). A chunk
/// that does not arrive by the deadline ends the body with an error, so the
/// client sees a truncated transfer rather than a complete-looking one.
///
/// # Arguments
/// * `stream` - the object's bytes.
/// * `deadline` - when the whole transfer must be over.
/// * `permit` - the transfer's slot, released when the task ends.
///
/// # Returns
/// The body.
#[tracing::instrument(level = "trace", skip_all)]
fn bounded_body(mut stream: BodyStream, deadline: Instant, permit: OwnedSemaphorePermit) -> Body {
    // A channel is a queue between two tasks, like Python's `asyncio.Queue`;
    // `send` waits while it holds two chunks, which is the back-pressure.
    let (sender, receiver) = tokio::sync::mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(2);
    tokio::spawn(async move {
        // Dropped when the task ends, on every path below.
        let _permit = permit;
        loop {
            let item = match tokio::time::timeout_at(deadline, stream.next()).await {
                Ok(Some(item)) => item,
                Ok(None) => return,
                Err(_elapsed) => {
                    // Best effort: a full channel means the client is not
                    // reading, and it sees the body end short instead.
                    let _ = sender.try_send(Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "the transfer took too long",
                    )));
                    return;
                }
            };
            let failed = item.is_err();
            // Err: the deadline passed while the channel was full, or the
            // client dropped the body.
            if !matches!(
                tokio::time::timeout_at(deadline, sender.send(item)).await,
                Ok(Ok(()))
            ) {
                return;
            }
            if failed {
                return;
            }
        }
    });
    // `unfold` builds a stream from a state and an async step, like a Python
    // generator that carries its own variables.
    Body::from_stream(futures_util::stream::unfold(
        receiver,
        |mut receiver| async move { receiver.recv().await.map(|item| (item, receiver)) },
    ))
}

/// The 404 for an object the database says exists but the bucket does not
/// have: an integrity error, logged with the bucket and the catalog id (never
/// a name or a digest).
///
/// # Arguments
/// * `bucket` - the catalog's bucket.
/// * `catalog_id` - the catalog's registry id.
///
/// # Returns
/// The response.
#[tracing::instrument(level = "debug", skip_all)]
fn object_missing(bucket: &BucketHandle, catalog_id: i64) -> Response {
    split_event!(
        error,
        {},
        { bucket = %bucket.name, catalog_id = catalog_id, },
        "an attachment's object is missing from its bucket (integrity error)"
    );
    (
        StatusCode::NOT_FOUND,
        Json(json!({
            "error": "NotFound",
            "message": "the attachment's bytes are missing from storage",
        })),
    )
        .into_response()
}

/// Everything a download does between the permit and the first byte: the
/// store, the blob row's incarnation, the bucket and the object's stream.
///
/// # Arguments
/// * `app` - the shared state.
/// * `catalog` - the catalog row the token was checked against.
/// * `grant` - the verified token's contents.
///
/// # Returns
/// The object's stream and its size.
///
/// # Errors
/// The response to send instead: 410 for purged bytes, 404 for a lost
/// object, and the store's or bucket's own refusal.
#[tracing::instrument(level = "debug", skip_all)]
async fn open_object(
    app: &Arc<App>,
    catalog: &crate::store::catalogs::CatalogRow,
    grant: &DownloadGrant,
) -> Result<(BodyStream, u64), Box<Response>> {
    let purged = || {
        Box::new(
            AppError(OkfError::AttachmentPurged {
                path: grant.name.as_str().to_string(),
            })
            .into_response(),
        )
    };
    let db = app
        .store_db(&catalog.store)
        .await
        .map_err(|error| Box::new(refusal(error)))?;
    // 410 unless the bytes the token was minted for are still the catalog's:
    // a purge deletes the row, and a later upload of the same bytes starts a
    // new incarnation, which this token must never serve.
    let stored = match blob(&db, grant.catalog_id, &grant.sha256).await {
        Ok(Some(stored)) if stored.incarnation == grant.incarnation => stored,
        Ok(_) => return Err(purged()),
        Err(error) => return Err(Box::new(refusal(error))),
    };
    let bucket = BucketHandle::open(app, catalog)
        .await
        .map_err(|error| Box::new(AppError(error).into_response()))?;
    let object = ObjectKey::blob(&bucket.prefix, grant.catalog_id, &grant.sha256);
    match bucket.store.get_stream(&object).await {
        Ok(stream) => Ok((stream, stored.size)),
        Err(AttachmentError::NotFound) => Err(Box::new(object_missing(&bucket, grant.catalog_id))),
        Err(error) => Err(Box::new(
            AppError(error.into_okf(&bucket.name)).into_response(),
        )),
    }
}

/// `GET /attachments/download/{token}`: streams the attachment the token
/// names.
///
/// Order: the token, then the user's read access, then (under the transfer
/// cap) the blob row's incarnation, and only then the bucket. No range
/// requests: the whole object is always sent.
///
/// # Arguments
/// * `app` - the shared state.
/// * `token` - the signed download token from the path.
///
/// # Returns
/// 200 with the bytes; 401 for any token or access failure (one body); 410
/// for bytes purged since the token was minted; 404 for an object the bucket
/// lost; 503 when the transfer cap is full (with `Retry-After`), the bucket is
/// unreachable, or the object did not open within `transfer_timeout`.
// The token in the URL is the credential, so nothing here logs the request's
// path: `skip_all` keeps arguments out of the span.
#[tracing::instrument(level = "debug", skip_all)]
async fn download(State(app): State<Arc<App>>, Path(token): Path<String>) -> Response {
    let Some(key) = app.attachment_key() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let now = u64::try_from(app.clock().now().timestamp()).unwrap_or(0);
    let Ok(grant) = key.verify_download(&token, now) else {
        return rejected();
    };
    let catalog = match recheck_read(&app, &grant).await {
        Ok(catalog) => catalog,
        Err(response) => return *response,
    };
    // Held by the body until the last byte is sent.
    let Ok(permit) = Arc::clone(app.transfers()).try_acquire_owned() else {
        return busy();
    };
    let deadline = Instant::now() + app.config().attachments.transfer_timeout;
    // The whole preparation (blob row, store, bucket, open) is bounded by the
    // deadline, so a stuck database or bucket cannot hold the permit. `permit`
    // is not moved in: it drops with this function on every early return.
    let prepared = tokio::time::timeout_at(deadline, open_object(&app, &catalog, &grant)).await;
    let (stream, size) = match prepared {
        Ok(Ok(opened)) => opened,
        Ok(Err(response)) => return *response,
        Err(_elapsed) => return busy(),
    };
    let mut response = Response::new(bounded_body(stream, deadline, permit));
    let headers = response.headers_mut();
    // `from_str` fails only for a byte a header cannot hold; the type was
    // validated when the manifest was staged, so the fallback is a guard.
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_str(&grant.media_type)
            .unwrap_or(HeaderValue::from_static(FALLBACK_MEDIA_TYPE)),
    );
    headers.insert(header::CONTENT_LENGTH, HeaderValue::from(size));
    headers.insert(
        header::CONTENT_DISPOSITION,
        HeaderValue::from_str(&content_disposition(&grant.name))
            .unwrap_or(HeaderValue::from_static("attachment")),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(DOWNLOAD_CSP),
    );
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    response
}
