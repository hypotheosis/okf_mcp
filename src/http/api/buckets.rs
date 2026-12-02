//! `/api/v1/buckets` and `PUT /stores/{store}/bucket` (attachments plan, Task 6):
//! what `okf-mcp buckets ...` and `okf-mcp stores set-bucket` do.
//!
//! Access: every route needs an admin key that reaches every catalog, reading
//! included (a bucket's endpoint and credential reference are server-wide
//! operator detail). A provisioner reaches none of these: they are not in
//! [`super::PROVISIONER_ROUTES`].
//!
//! A reply never carries a secret. A bucket's `credential` is a reference (a
//! variable's prefix, a secret's or role's ARN), shown as it was written, and a
//! refused reachability check names no host, directory or credential.

use std::path::PathBuf;
use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::{get, put};
use axum::{Extension, Json, Router};
use serde::{Deserialize, Serialize};
use url::Url;

use crate::app::App;
use crate::attachments::buckets::{
    default_credential, default_download, BucketBackend, BucketName, BucketRow, DownloadMode,
};
use crate::auth::Principal;
use crate::clock::format_timestamp;
use crate::error::OkfError;
use crate::http::api::require_every_catalog;
use crate::http::AppError;
use crate::store::audit::AuditActor;
use crate::store::buckets::{self, backend_str, download_str, BucketSummary};
use crate::stores::StoreName;
use crate::telemetry::subscriber::split_event;

/// One bucket as the API shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct BucketView {
    /// Its name.
    pub name: String,
    /// `s3` or `filesystem`.
    pub backend: &'static str,
    /// The S3 bucket (S3 only).
    pub bucket: Option<String>,
    /// The S3 region, if set.
    pub region: Option<String>,
    /// The S3-compatible endpoint, if set.
    pub endpoint: Option<String>,
    /// The endpoint callers reach, when it differs.
    pub public_endpoint: Option<String>,
    /// Whether the bucket is addressed as `endpoint/bucket`.
    pub force_path_style: bool,
    /// The directory (filesystem only).
    pub root: Option<String>,
    /// `presign` or `proxy`.
    pub download: &'static str,
    /// The key prefix.
    pub prefix: String,
    /// The credential reference as written; never a credential.
    pub credential: String,
    /// When it was added.
    pub created_at: String,
    /// When it last changed.
    pub updated_at: String,
    /// How many catalogs name it.
    pub catalogs: i64,
    /// The stores that name it, sorted.
    pub stores: Vec<String>,
}

impl From<BucketSummary> for BucketView {
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(uninstrumented_fn, reason = "maps a value, no I/O")
    )]
    fn from(summary: BucketSummary) -> Self {
        let BucketSummary {
            row,
            created_at,
            updated_at,
            catalogs,
            stores,
        } = summary;
        Self {
            name: row.name.to_string(),
            backend: backend_str(row.backend),
            bucket: row.bucket,
            region: row.region,
            endpoint: row.endpoint.map(String::from),
            public_endpoint: row.public_endpoint.map(String::from),
            force_path_style: row.force_path_style,
            root: row.root.map(|root| root.to_string_lossy().into_owned()),
            download: download_str(row.download),
            prefix: row.prefix,
            credential: row.credential,
            created_at: format_timestamp(created_at),
            updated_at: format_timestamp(updated_at),
            catalogs,
            stores,
        }
    }
}

/// `GET /buckets`' answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct BucketsView {
    /// Every bucket, in name order.
    pub buckets: Vec<BucketView>,
}

/// The settings of a bucket, as `POST` and `PUT` take them.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct BucketSettings {
    /// Where its objects are kept.
    backend: BucketBackend,
    /// The S3 bucket (S3 only).
    #[serde(default)]
    bucket: Option<String>,
    /// The S3 region.
    #[serde(default)]
    region: Option<String>,
    /// An S3-compatible service's endpoint.
    #[serde(default)]
    endpoint: Option<Url>,
    /// The endpoint callers reach when it differs.
    #[serde(default)]
    public_endpoint: Option<Url>,
    /// Address the bucket as `endpoint/bucket`.
    #[serde(default)]
    force_path_style: bool,
    /// The directory (filesystem only).
    #[serde(default)]
    root: Option<PathBuf>,
    /// How downloads reach callers (default `presign`; a filesystem bucket
    /// must say `proxy`).
    #[serde(default = "default_download")]
    download: DownloadMode,
    /// A key prefix inside the bucket or directory.
    #[serde(default)]
    prefix: String,
    /// `default-chain`, `env:<PREFIX>`, `secrets-manager:<arn>` or
    /// `assume-role:<arn>[ <external id>]`. Never a secret.
    #[serde(default = "default_credential")]
    credential: String,
}

impl BucketSettings {
    /// The row these settings make for bucket `name`.
    ///
    /// # Arguments
    /// * `name` - the bucket's name.
    ///
    /// # Returns
    /// The row.
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(uninstrumented_fn, reason = "maps a value, no I/O")
    )]
    fn into_row(self, name: BucketName) -> BucketRow {
        BucketRow {
            name,
            backend: self.backend,
            bucket: self.bucket,
            region: self.region,
            endpoint: self.endpoint,
            public_endpoint: self.public_endpoint,
            force_path_style: self.force_path_style,
            root: self.root,
            download: self.download,
            prefix: self.prefix,
            credential: self.credential,
        }
    }
}

/// `POST /buckets`' body: a name and the settings.
#[derive(Debug, Deserialize)]
struct AddBucketBody {
    /// Its name (`[a-z0-9-]+`, at most 63 characters; not `default`).
    name: BucketName,
    /// The rest, beside the name.
    // `flatten` reads the settings' keys from the same object. It turns off
    // serde's unknown-field check on this struct, so `BucketSettings` (whose
    // own `deny_unknown_fields` also stops working under `flatten`) is checked
    // by hand in `add_bucket`: see `reject_unknown_fields`.
    #[serde(flatten)]
    settings: serde_json::Map<String, serde_json::Value>,
}

/// `PUT /stores/{store}/bucket`'s body.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoreBucketBody {
    /// The bucket, or `null` for `default`.
    bucket: Option<BucketName>,
}

/// The answer to a store's bucket change.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct StoreBucketView {
    /// The store.
    pub store: String,
    /// Its bucket now, `null` when it uses `default`.
    pub bucket: Option<String>,
    /// Whether it changed (`false`: it already was so).
    pub changed: bool,
}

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
        .route("/buckets", get(list_buckets).post(add_bucket))
        .route(
            "/buckets/{name}",
            get(show_bucket).put(replace_bucket).delete(remove_bucket),
        )
        .route("/stores/{store}/bucket", put(set_store_bucket))
}

/// Reads a bucket name from a path.
///
/// # Arguments
/// * `text` - the path segment.
///
/// # Returns
/// The name.
///
/// # Errors
/// [`OkfError::UnknownName`] for text that is no bucket name: no bucket has it.
#[tracing::instrument(level = "trace", skip_all)]
fn bucket_name(text: &str) -> Result<BucketName, OkfError> {
    BucketName::new(text).map_err(|_| buckets::unknown_bucket(text))
}

/// `GET /buckets`: every bucket.
///
/// # Errors
/// 403 unless the caller is an admin reaching every catalog; 500 for a
/// database failure.
#[tracing::instrument(level = "debug", skip_all)]
async fn list_buckets(
    State(app): State<Arc<App>>,
    Extension(principal): Extension<Arc<Principal>>,
) -> Result<Json<BucketsView>, AppError> {
    require_every_catalog(&principal)?;
    let summaries = buckets::summaries(app.accounts().executor()).await?;
    Ok(Json(BucketsView {
        buckets: summaries.into_iter().map(BucketView::from).collect(),
    }))
}

/// `GET /buckets/{name}`: one bucket.
///
/// # Errors
/// 403 unless the caller is an admin reaching every catalog; 404 for an
/// unknown bucket; 500 for a database failure.
#[tracing::instrument(level = "debug", skip_all)]
async fn show_bucket(
    State(app): State<Arc<App>>,
    Extension(principal): Extension<Arc<Principal>>,
    Path(name): Path<String>,
) -> Result<Json<BucketView>, AppError> {
    require_every_catalog(&principal)?;
    let name = bucket_name(&name)?;
    let summary = buckets::summary(app.accounts().executor(), &name).await?;
    Ok(Json(BucketView::from(summary)))
}

/// Reads the settings out of a flattened object, refusing keys it does not know
/// (a misspelt key is an error, not a silent default).
///
/// # Arguments
/// * `settings` - the body's keys other than `name`.
///
/// # Returns
/// The settings.
///
/// # Errors
/// [`OkfError::Refused`] (409) for an unknown key or a value of the wrong type.
#[tracing::instrument(level = "trace", skip_all)]
fn settings_of(
    settings: serde_json::Map<String, serde_json::Value>,
) -> Result<BucketSettings, OkfError> {
    serde_json::from_value(serde_json::Value::Object(settings)).map_err(|error| OkfError::Refused {
        reason: format!("invalid bucket settings: {error}"),
    })
}

/// `POST /buckets`: adds a bucket, after checking that it can be reached.
///
/// # Returns
/// 201 and the bucket.
///
/// # Errors
/// 403 unless the caller is an admin reaching every catalog; 409 for a name
/// already used, `default`, a malformed row or credential reference (refused
/// here, not at first use), or a bucket that cannot be reached (the reply
/// names no host, directory or credential); 500 for
/// a database failure.
#[tracing::instrument(level = "debug", skip_all)]
async fn add_bucket(
    State(app): State<Arc<App>>,
    Extension(principal): Extension<Arc<Principal>>,
    actor: AuditActor,
    Json(body): Json<AddBucketBody>,
) -> Result<(StatusCode, Json<BucketView>), AppError> {
    require_every_catalog(&principal)?;
    let name = body.name;
    let row = settings_of(body.settings)?.into_row(name);
    let added = buckets::add(
        app.accounts().executor(),
        app.buckets(),
        row,
        &actor,
        app.clock().now(),
    )
    .await?;
    split_event!(
        info,
        { backend = backend_str(added.row.backend), },
        { bucket = %added.row.name, key_id = %principal.key_id, actor = %principal.actor, },
        "bucket added"
    );
    Ok((StatusCode::CREATED, Json(BucketView::from(added))))
}

/// `PUT /buckets/{name}`: replaces a bucket's settings (the whole body, as
/// `POST` takes it, without `name`). `backend`, `bucket`, `prefix` and `root`
/// cannot change while a catalog or store names the bucket; the other fields
/// can.
///
/// # Errors
/// 403 unless the caller is an admin reaching every catalog; 404 for an
/// unknown bucket; 409 for a location change to a bucket in use (the reply names
/// the fields), `default`, an unknown key or a malformed row or credential
/// reference, or a bucket that cannot be reached; 422 for a body that is not a JSON
/// object; 500 for a database failure.
#[tracing::instrument(level = "debug", skip_all)]
async fn replace_bucket(
    State(app): State<Arc<App>>,
    Extension(principal): Extension<Arc<Principal>>,
    actor: AuditActor,
    Path(name): Path<String>,
    Json(settings): Json<serde_json::Map<String, serde_json::Value>>,
) -> Result<Json<BucketView>, AppError> {
    require_every_catalog(&principal)?;
    // The name first, so a malformed one is 404 whatever the body holds; the
    // body is read as `POST` reads it, so an unknown key gets the same status.
    let name = bucket_name(&name)?;
    let row = settings_of(settings)?.into_row(name);
    let (summary, changed) = buckets::replace(
        app.accounts().executor(),
        app.buckets(),
        row,
        &actor,
        app.clock().now(),
    )
    .await?;
    if changed {
        split_event!(
            info,
            {},
            { bucket = %summary.row.name, key_id = %principal.key_id, actor = %principal.actor, },
            "bucket changed"
        );
    }
    Ok(Json(BucketView::from(summary)))
}

/// `DELETE /buckets/{name}`: removes a bucket nothing names.
///
/// # Returns
/// 204.
///
/// # Errors
/// 403 unless the caller is an admin reaching every catalog; 404 for an
/// unknown bucket; 409 for `default` or a bucket a catalog or store names; 500
/// for a database failure.
#[tracing::instrument(level = "debug", skip_all)]
async fn remove_bucket(
    State(app): State<Arc<App>>,
    Extension(principal): Extension<Arc<Principal>>,
    actor: AuditActor,
    Path(name): Path<String>,
) -> Result<StatusCode, AppError> {
    require_every_catalog(&principal)?;
    let name = bucket_name(&name)?;
    buckets::remove(app.accounts().executor(), &name, &actor, app.clock().now()).await?;
    split_event!(
        info,
        {},
        { bucket = %name, key_id = %principal.key_id, actor = %principal.actor, },
        "bucket removed"
    );
    Ok(StatusCode::NO_CONTENT)
}

/// `PUT /stores/{store}/bucket`: the bucket catalogs created on the store from
/// now on use (`{bucket}`), or `null` for `default`. Existing catalogs keep
/// theirs.
///
/// # Errors
/// 403 unless the caller is an admin reaching every catalog; 404 for an
/// unknown store or bucket; 422 for a malformed body; 500 for a database
/// failure.
#[tracing::instrument(level = "debug", skip_all)]
async fn set_store_bucket(
    State(app): State<Arc<App>>,
    Extension(principal): Extension<Arc<Principal>>,
    actor: AuditActor,
    Path(store): Path<String>,
    Json(body): Json<StoreBucketBody>,
) -> Result<Json<StoreBucketView>, AppError> {
    require_every_catalog(&principal)?;
    let store = StoreName::parse(&store).map_err(|_| OkfError::UnknownName {
        noun: "store",
        name: store.clone(),
    })?;
    let changed = buckets::set_store_bucket(
        app.accounts().executor(),
        &store,
        body.bucket.as_ref(),
        &actor,
        app.clock().now(),
    )
    .await?;
    Ok(Json(StoreBucketView {
        store: store.to_string(),
        bucket: body.bucket.map(|bucket| bucket.to_string()),
        changed,
    }))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use crate::http::api::testing::{
        app, assert_matrix_with, every_catalog_admin, keys, send, Row,
    };
    use crate::store::audit::testing::entries;

    /// The body of a filesystem bucket rooted at `root`.
    fn body(root: &std::path::Path) -> serde_json::Value {
        json!({"backend": "filesystem", "root": root, "download": "proxy"})
    }

    /// `POST /buckets` with `name` and `settings` merged.
    fn add_body(name: &str, root: &std::path::Path) -> serde_json::Value {
        let mut merged = body(root);
        merged["name"] = json!(name);
        merged
    }

    #[tokio::test]
    async fn bucket_endpoints_refuse_non_admins_and_provisioners() {
        let test = app().await;
        let keys = keys(&test).await;
        let dir = tempfile::tempdir().expect("a temporary directory");
        let row = |method: &'static str, uri: &str, body: Option<serde_json::Value>| Row {
            method,
            uri: uri.to_string(),
            body,
            read: 403,
            write: 403,
            // An admin key on `main` is an admin, but reaches one catalog.
            admin: 403,
            stranger: 403,
        };
        assert_matrix_with(
            &test,
            &keys,
            &[
                row("GET", "/api/v1/buckets", None),
                row(
                    "POST",
                    "/api/v1/buckets",
                    Some(add_body("archive", dir.path())),
                ),
                row("GET", "/api/v1/buckets/archive", None),
                row("PUT", "/api/v1/buckets/archive", Some(body(dir.path()))),
                row("DELETE", "/api/v1/buckets/archive", None),
                row(
                    "PUT",
                    "/api/v1/stores/main/bucket",
                    Some(json!({"bucket": null})),
                ),
            ],
        )
        .await;

        // A provisioner key reaches none of them.
        let root = every_catalog_admin(&test).await;
        let (status, created) = send(
            &test,
            "POST",
            "/api/v1/keys",
            Some(&root),
            Some(json!({"name": "prov", "provisioner": true, "user": crate::db::TEST_USER})),
        )
        .await;
        assert_eq!(status.as_u16(), 200, "{created}");
        let secret = created["secret"].as_str().expect("a bearer secret");
        for (method, uri, request) in [
            ("GET", "/api/v1/buckets", None),
            (
                "POST",
                "/api/v1/buckets",
                Some(add_body("archive", dir.path())),
            ),
            ("GET", "/api/v1/buckets/archive", None),
            ("PUT", "/api/v1/buckets/archive", Some(body(dir.path()))),
            ("DELETE", "/api/v1/buckets/archive", None),
            (
                "PUT",
                "/api/v1/stores/main/bucket",
                Some(json!({"bucket": null})),
            ),
        ] {
            let (status, _) = send(&test, method, uri, Some(secret), request).await;
            assert_eq!(status.as_u16(), 403, "{method} {uri}");
        }
    }

    #[tokio::test]
    async fn an_admin_adds_lists_changes_and_removes_a_bucket() {
        let test = app().await;
        crate::db::main_in_the_account_database(test.app.accounts().executor()).await;
        let root = every_catalog_admin(&test).await;
        let dir = tempfile::tempdir().expect("a temporary directory");

        let (added, view) = send(
            &test,
            "POST",
            "/api/v1/buckets",
            Some(&root),
            Some(add_body("archive", dir.path())),
        )
        .await;
        let (_, listing) = send(&test, "GET", "/api/v1/buckets", Some(&root), None).await;
        let mut changed_body = body(dir.path());
        changed_body["credential"] = json!("env:ARCHIVE");
        let (changed, shown) = send(
            &test,
            "PUT",
            "/api/v1/buckets/archive",
            Some(&root),
            Some(changed_body),
        )
        .await;
        let (set, set_view) = send(
            &test,
            "PUT",
            "/api/v1/stores/main/bucket",
            Some(&root),
            Some(json!({"bucket": "archive"})),
        )
        .await;
        let (in_use, _) = send(
            &test,
            "DELETE",
            "/api/v1/buckets/archive",
            Some(&root),
            None,
        )
        .await;
        let (cleared, _) = send(
            &test,
            "PUT",
            "/api/v1/stores/main/bucket",
            Some(&root),
            Some(json!({"bucket": null})),
        )
        .await;
        let (removed, _) = send(
            &test,
            "DELETE",
            "/api/v1/buckets/archive",
            Some(&root),
            None,
        )
        .await;
        let (gone, _) = send(&test, "GET", "/api/v1/buckets/archive", Some(&root), None).await;

        assert_eq!(added.as_u16(), 201, "{view}");
        assert_eq!(view["credential"], "default-chain");
        assert_eq!(listing["buckets"].as_array().map(Vec::len), Some(1));
        assert_eq!(changed.as_u16(), 200, "{shown}");
        assert_eq!(shown["credential"], "env:ARCHIVE");
        assert_eq!(
            (set.as_u16(), set_view["changed"].clone()),
            (200, json!(true))
        );
        assert_eq!(in_use.as_u16(), 409);
        assert_eq!(cleared.as_u16(), 200);
        assert_eq!(removed.as_u16(), 204);
        assert_eq!(gone.as_u16(), 404);
        let pool = test.app.accounts().executor();
        assert_eq!(entries(pool, "bucket.added").await.len(), 1);
        assert_eq!(entries(pool, "bucket.changed").await.len(), 1);
        assert_eq!(entries(pool, "bucket.removed").await.len(), 1);
        assert_eq!(entries(pool, "store.bucket_changed").await.len(), 2);
    }

    #[tokio::test]
    async fn a_referenced_buckets_location_cannot_change_through_the_api() {
        let test = app().await;
        crate::db::main_in_the_account_database(test.app.accounts().executor()).await;
        let root = every_catalog_admin(&test).await;
        let dir = tempfile::tempdir().expect("a temporary directory");
        let other = tempfile::tempdir().expect("a second directory");
        send(
            &test,
            "POST",
            "/api/v1/buckets",
            Some(&root),
            Some(add_body("archive", dir.path())),
        )
        .await;
        send(
            &test,
            "PUT",
            "/api/v1/stores/main/bucket",
            Some(&root),
            Some(json!({"bucket": "archive"})),
        )
        .await;

        let (status, reply) = send(
            &test,
            "PUT",
            "/api/v1/buckets/archive",
            Some(&root),
            Some(body(other.path())),
        )
        .await;

        assert_eq!(status.as_u16(), 409, "{reply}");
        let text = reply.to_string();
        assert!(text.contains("root"), "{text}");
        assert!(
            !text.contains(other.path().to_str().expect("UTF-8")),
            "{text}"
        );
    }

    #[tokio::test]
    async fn adding_an_unreachable_bucket_through_the_api_leaks_nothing() {
        let test = app().await;
        let root = every_catalog_admin(&test).await;
        let dir = tempfile::tempdir().expect("a temporary directory");
        let missing = dir.path().join("nowhere");

        let (status, reply) = send(
            &test,
            "POST",
            "/api/v1/buckets",
            Some(&root),
            Some(add_body("lost", &missing)),
        )
        .await;

        assert_eq!(status.as_u16(), 409, "{reply}");
        let text = reply.to_string();
        assert!(
            !text.contains(dir.path().to_str().expect("UTF-8")),
            "{text}"
        );
        let (_, listing) = send(&test, "GET", "/api/v1/buckets", Some(&root), None).await;
        assert_eq!(listing["buckets"].as_array().map(Vec::len), Some(0));
    }

    #[tokio::test]
    async fn the_configured_default_and_unknown_settings_are_refused() {
        let test = app().await;
        let root = every_catalog_admin(&test).await;
        let dir = tempfile::tempdir().expect("a temporary directory");
        let mut misspelt = add_body("archive", dir.path());
        misspelt["forcepathstyle"] = json!(true);

        let (default, _) = send(
            &test,
            "POST",
            "/api/v1/buckets",
            Some(&root),
            Some(add_body("default", dir.path())),
        )
        .await;
        let (unknown, _) = send(
            &test,
            "POST",
            "/api/v1/buckets",
            Some(&root),
            Some(misspelt),
        )
        .await;
        let (no_default_delete, _) = send(
            &test,
            "DELETE",
            "/api/v1/buckets/default",
            Some(&root),
            None,
        )
        .await;

        let mut misspelt_put = body(dir.path());
        misspelt_put["forcepathstyle"] = json!(true);
        let (unknown_put, _) = send(
            &test,
            "PUT",
            "/api/v1/buckets/archive",
            Some(&root),
            Some(misspelt_put),
        )
        .await;

        let (malformed_name, _) = send(
            &test,
            "PUT",
            "/api/v1/buckets/Not_A_Name",
            Some(&root),
            Some(json!({"forcepathstyle": true})),
        )
        .await;

        assert_eq!(
            malformed_name.as_u16(),
            404,
            "the name is read before the body"
        );
        assert_eq!(default.as_u16(), 409);
        assert_eq!(unknown.as_u16(), 409);
        assert_eq!(unknown_put.as_u16(), 409, "the same status as POST");
        assert_eq!(no_default_delete.as_u16(), 409);
    }
}
