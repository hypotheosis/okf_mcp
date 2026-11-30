//! `/api/v1/oauth/codes` (OAuth design "Sign-in codes"): what
//! `okf-mcp oauth code ...` does, over HTTP. Grants are listed and revoked
//! through `/api/v1/keys`, whose views carry `kind` and `client_name`.
//!
//! Access is the key area's (`api::keys`, M9 Task 2 "Security decisions"):
//! - every route needs an admin key;
//! - an admin manages only codes inside its reach (`manages_grants`); any
//!   other code is a 404, like an unknown id;
//! - a new code may name only catalogs the caller reaches, and `all: true`
//!   needs a caller that reaches every catalog;
//! - only `POST /oauth/codes` answers a code, once; nothing answers its hash.
//!
//! Codes are read from the database on every use, never cached, so these
//! handlers have no cache to refresh (M10 Task 4, Decision 4).

use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::routing::{delete, get, put};
use axum::{Extension, Json, Router};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::app::App;
use crate::auth::Principal;
use crate::clock::format_timestamp;
use crate::error::OkfError;
use crate::http::api::keys::{manages_grants, parse_access, requested_grants, AssignUserBody};
use crate::http::api::paging::CredentialPageQuery;
use crate::http::api::people::code_page;
use crate::http::api::require_admin;
use crate::http::AppError;
use crate::store::oauth::codes::{self, NewSignInCode, SignInCodeRecord};

/// One sign-in code as the API shows it: never the code or its hash.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct SignInCodeView {
    /// Its immutable id (the `{id}` of `DELETE`).
    pub id: String,
    /// Its label.
    pub name: String,
    /// The grant's actor.
    pub actor: String,
    /// `read` or `write`.
    pub access: &'static str,
    /// The grant reaches every catalog.
    pub all_catalogs: bool,
    /// The grant's catalogs, sorted.
    pub catalogs: Vec<String>,
    /// The grant's default catalog.
    pub default_catalog: Option<String>,
    /// `live`, `expired`, `redeemed` or `revoked`, as of the request.
    pub state: &'static str,
    /// When it was minted.
    pub created_at: String,
    /// When it stops working unredeemed.
    pub expires_at: String,
    /// When it was redeemed.
    pub redeemed_at: Option<String>,
    /// The grant (key id) it became.
    pub grant_id: Option<String>,
    /// When it was revoked.
    pub revoked_at: Option<String>,
    /// The user it belongs to (`None`: unassigned, from before users existed).
    pub user: Option<String>,
}

impl SignInCodeView {
    /// The view of `record` at `now` (its state depends on the time).
    ///
    /// # Arguments
    /// * `record` - the stored code.
    /// * `now` - the request's time.
    ///
    /// # Returns
    /// The view, timestamps formatted.
    #[tracing::instrument(level = "debug", skip_all)]
    pub(crate) fn new(record: SignInCodeRecord, now: DateTime<Utc>) -> Self {
        let state = record.state(now).as_str();
        // Destructuring names every field: a field added to the record later
        // fails to compile here until someone decides whether the API shows it.
        let SignInCodeRecord {
            id,
            name,
            access,
            all_catalogs,
            catalogs,
            default_catalog,
            actor,
            created_at,
            expires_at,
            redeemed_at,
            grant_id,
            revoked_at,
            user,
        } = record;
        Self {
            id,
            name,
            actor,
            access: access.as_str(),
            all_catalogs,
            catalogs,
            default_catalog,
            state,
            created_at: format_timestamp(created_at),
            expires_at: format_timestamp(expires_at),
            redeemed_at: redeemed_at.map(format_timestamp),
            grant_id,
            revoked_at: revoked_at.map(format_timestamp),
            user,
        }
    }
}

/// `GET /oauth/codes`' answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct SignInCodeList {
    /// The codes the caller manages, newest first, in every state.
    pub codes: Vec<SignInCodeView>,
    /// The `after` of the next page; absent on the last page (issue #1249).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next: Option<String>,
    /// `oauth.code_max_expiry` in seconds: the longest a new code may stay
    /// valid, so a client can offer only the choices the server accepts.
    pub max_expiry_secs: u64,
}

/// `POST /oauth/codes`' answer: the new code's view and, this once, the code.
// `Debug` by hand, so a stray `{:?}` can never print the code.
#[derive(Clone, PartialEq, Eq, Serialize)]
pub(crate) struct CreatedSignInCodeView {
    /// The new code.
    pub code: SignInCodeView,
    /// The `okfsc_` code. Not stored; it cannot be shown again.
    pub secret: String,
}

impl std::fmt::Debug for CreatedSignInCodeView {
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(
            uninstrumented_fn,
            reason = "Display/Debug impl: runs while the subscriber formats an event"
        )
    )]
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CreatedSignInCodeView")
            .field("code", &self.code)
            .field("secret", &"<redacted>")
            .finish()
    }
}

/// `POST /oauth/codes`' body. `deny_unknown_fields` turns a misspelt field
/// into a 422.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateCodeBody {
    /// Label, `[A-Za-z0-9._-]+`.
    name: String,
    /// The grant's actor (absent or blank: the code's name).
    actor: Option<String>,
    /// `read` or `write`.
    access: String,
    /// Grant every catalog.
    #[serde(default)]
    all: bool,
    /// The catalogs to grant (without `all`).
    #[serde(default)]
    catalogs: Vec<String>,
    /// The default catalog (empty or absent: none).
    default_catalog: Option<String>,
    /// How long it stays valid (`humantime`: `2h`, `3d`; absent or empty: 24h).
    expires_in: Option<String>,
    /// The user the code, and the grant it becomes, belongs to (required;
    /// must exist).
    user: String,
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
        .route("/oauth/codes", get(list_codes).post(create_code))
        .route("/oauth/codes/{id}", delete(revoke_code))
        .route("/oauth/codes/{id}/user", put(assign_code_user))
}

/// The code with exactly this id, if `principal` is an admin that manages it.
///
/// # Arguments
/// * `app` - the application.
/// * `principal` - the caller.
/// * `id` - the code's id.
///
/// # Returns
/// The code's record.
///
/// # Errors
/// [`OkfError::Forbidden`] below admin; [`OkfError::NotFound`] for an unknown
/// id or a code the caller does not manage (worded alike); [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all)]
async fn managed_code(
    app: &App,
    principal: &Principal,
    id: &str,
) -> Result<SignInCodeRecord, OkfError> {
    require_admin(principal)?;
    // One row by id (issue #1080), then the same `manages_grants` check as
    // before: an unknown id and a code the caller does not manage answer alike.
    codes::record_by_id(app.accounts().executor(), id)
        .await?
        .filter(|code| manages_grants(principal, code.all_catalogs, &code.catalogs))
        .ok_or_else(|| OkfError::NotFound {
            path: format!("oauth/codes/{id}"),
        })
}

/// `GET /oauth/codes?after=&limit=`: one page of the codes the caller
/// manages, newest first, with `next` while more follow (issue #1249). Each
/// page seeks the index `sign_in_codes_page` to the cursor, so the read costs
/// the page, not every code.
///
/// # Errors
/// 403 below admin; 400 for a malformed `after`; 500 if the codes cannot be
/// read.
#[tracing::instrument(level = "debug", skip_all)]
async fn list_codes(
    State(app): State<Arc<App>>,
    Extension(principal): Extension<Arc<Principal>>,
    Query(query): Query<CredentialPageQuery>,
) -> Result<Json<SignInCodeList>, AppError> {
    require_admin(&principal)?;
    // Before anything is read: a malformed cursor is a 400.
    let after = codes::CodeCursor::parse(query.after.as_deref())?;
    let now = app.clock().now();
    // The database narrows to the caller's reach (issue #1080); the same
    // check still runs on every code that comes back.
    let reaching = crate::http::api::keys::reach_names(&principal);
    let page = code_page(
        &app,
        codes::CodeFilter {
            reaching: reaching.as_deref(),
            ..Default::default()
        },
        after,
        query.size(),
        |code| manages_grants(&principal, code.all_catalogs, &code.catalogs),
    )
    .await?;
    Ok(Json(SignInCodeList {
        codes: page
            .items
            .into_iter()
            .map(|code| SignInCodeView::new(code, now))
            .collect(),
        next: page.next,
        max_expiry_secs: app.config().oauth.code_max_expiry.as_secs(),
    }))
}

/// `POST /oauth/codes`: mints a code and returns it, once.
///
/// # Errors
/// 403 below admin, or `all` from a scoped caller; 404 for a catalog the
/// caller does not reach, or an unknown user; 400 for an unknown `access` or
/// an unparsable `expires_in`; 409 for `admin` access, a bad name, no
/// catalogs, `all` with `catalogs`, an ungranted default, or an expiry past
/// `oauth.code_max_expiry`; 422 for an unknown or missing field.
#[tracing::instrument(level = "debug", skip_all)]
async fn create_code(
    State(app): State<Arc<App>>,
    audit: crate::store::audit::AuditActor,
    Extension(principal): Extension<Arc<Principal>>,
    Json(body): Json<CreateCodeBody>,
) -> Result<Json<CreatedSignInCodeView>, AppError> {
    require_admin(&principal)?;
    let access = parse_access(&body.access)?;
    // `filter` turns `Some("")` (an empty form field) into `None`.
    let default_catalog = body
        .default_catalog
        .as_deref()
        .filter(|name| !name.is_empty());
    let grants = requested_grants(&principal, body.all, &body.catalogs, default_catalog)?;
    let requested = match body
        .expires_in
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
    {
        None => codes::DEFAULT_EXPIRY,
        Some(text) => humantime_serde::re::humantime::parse_duration(text).map_err(|error| {
            OkfError::InvalidPath {
                path: "expires_in".to_string(),
                reason: error.to_string(),
            }
        })?,
    };
    let now = app.clock().now();
    let expires_at = codes::expiry(now, requested, app.config().oauth.code_max_expiry)?;
    let new = NewSignInCode {
        name: &body.name,
        access,
        grants,
        default_catalog,
        // The store trims the actor and treats a blank one as the code's
        // name, so an absent one is passed as blank.
        actor: body.actor.as_deref().unwrap_or(""),
        expires_at,
        user: &body.user,
    };
    let created = codes::create(app.accounts().executor(), &new, &audit, now).await?;
    let record = managed_code(&app, &principal, &created.id).await?;
    Ok(Json(CreatedSignInCodeView {
        code: SignInCodeView::new(record, now),
        secret: created.code,
    }))
}

/// `DELETE /oauth/codes/{id}`: revokes a code nobody has redeemed.
///
/// # Errors
/// 403 below admin; 404 for a code the caller does not manage; 409 if it is
/// redeemed or already revoked.
#[tracing::instrument(level = "debug", skip_all)]
async fn revoke_code(
    State(app): State<Arc<App>>,
    audit: crate::store::audit::AuditActor,
    Extension(principal): Extension<Arc<Principal>>,
    Path(id): Path<String>,
) -> Result<Json<SignInCodeView>, AppError> {
    let target = managed_code(&app, &principal, &id).await?;
    let now = app.clock().now();
    codes::revoke(app.accounts().executor(), &target.id, &audit, now).await?;
    let record = managed_code(&app, &principal, &target.id).await?;
    Ok(Json(SignInCodeView::new(record, now)))
}

/// `PUT /oauth/codes/{id}/user`: makes the code (in any state) belong to
/// `user`. A grant it already became keeps its own user; reassign that
/// through `PUT /keys/{id}/user`. Codes are not cached, and this bumps no
/// generation, so there is no change message to apply.
///
/// # Errors
/// 403 below admin; 404 for a code the caller does not manage, or an
/// unknown user; 422 for a body without `user`.
#[tracing::instrument(level = "debug", skip_all)]
async fn assign_code_user(
    State(app): State<Arc<App>>,
    audit: crate::store::audit::AuditActor,
    Extension(principal): Extension<Arc<Principal>>,
    Path(id): Path<String>,
    Json(body): Json<AssignUserBody>,
) -> Result<Json<SignInCodeView>, AppError> {
    let target = managed_code(&app, &principal, &id).await?;
    codes::assign_user(
        app.accounts().executor(),
        &target.id,
        &body.user,
        &audit,
        app.clock().now(),
    )
    .await?;
    let record = managed_code(&app, &principal, &target.id).await?;
    Ok(Json(SignInCodeView::new(record, app.clock().now())))
}

#[cfg(test)]
mod tests {
    use chrono::{TimeDelta, Utc};
    use serde_json::json;

    use crate::http::api::testing::{app, assert_matrix, every_catalog_admin, keys, send, Row};
    use crate::mcp::testing::TestApp;
    use crate::store::audit::AuditActor;
    use crate::store::keys::{Access, Grants};
    use crate::store::oauth::codes::{self, CreatedSignInCode, NewSignInCode};

    /// Mints a code straight in the store, as `okf-mcp oauth code create` would.
    async fn stored(test: &TestApp, name: &str, catalog: &str) -> CreatedSignInCode {
        let grants = [catalog.to_string()];
        stored_with(test, name, Grants::Catalogs(&grants)).await
    }

    /// As [`stored`], with any grants.
    async fn stored_with(test: &TestApp, name: &str, grants: Grants<'_>) -> CreatedSignInCode {
        let new = NewSignInCode {
            name,
            access: Access::Read,
            grants,
            default_catalog: None,
            actor: "example-actor",
            expires_at: Utc::now() + TimeDelta::hours(1),
            user: crate::db::TEST_USER,
        };
        codes::create(
            test.app.accounts().executor(),
            &new,
            &crate::store::audit::AuditActor::cli(),
            Utc::now(),
        )
        .await
        .expect("mint a code")
    }

    #[tokio::test]
    async fn code_routes_need_an_admin_that_reaches_the_code() {
        let test = app().await;
        let code = stored(&test, "target", "main").await.id;
        // Callers run read, write, stranger, admin; the DELETE succeeds last.
        assert_matrix(
            &test,
            &[
                Row {
                    method: "GET",
                    uri: "/api/v1/oauth/codes".into(),
                    body: None,
                    read: 403,
                    write: 403,
                    admin: 200,
                    stranger: 200,
                },
                Row {
                    method: "POST",
                    uri: "/api/v1/oauth/codes".into(),
                    body: Some(json!({"user": crate::db::TEST_USER, "name": "made", "actor": "example-actor",
                                      "access": "read", "catalogs": ["main"]})),
                    read: 403,
                    write: 403,
                    admin: 200,
                    stranger: 404,
                },
                Row {
                    method: "PUT",
                    uri: format!("/api/v1/oauth/codes/{code}/user"),
                    body: Some(json!({"user": crate::db::TEST_USER})),
                    read: 403,
                    write: 403,
                    admin: 200,
                    stranger: 404,
                },
                Row {
                    method: "DELETE",
                    uri: format!("/api/v1/oauth/codes/{code}"),
                    body: None,
                    read: 403,
                    write: 403,
                    admin: 200,
                    stranger: 404,
                },
            ],
        )
        .await;
    }

    #[tokio::test]
    async fn create_returns_the_code_once_and_the_list_never_shows_it() {
        let test = app().await;
        let keys = keys(&test).await;
        let body = json!({"user": crate::db::TEST_USER, "name": "laptop", "actor": "example-actor", "access": "write",
                          "catalogs": ["main"], "default_catalog": "main", "expires_in": "2h"});

        let (status, created) = send(
            &test,
            "POST",
            "/api/v1/oauth/codes",
            Some(&keys.admin),
            Some(body),
        )
        .await;

        assert_eq!(status.as_u16(), 200, "{created}");
        let secret = created["secret"].as_str().expect("a secret").to_string();
        assert!(secret.starts_with(crate::keys::SIGN_IN_CODE_PREFIX));
        let code = &created["code"];
        assert_eq!(code["name"], "laptop");
        assert_eq!(code["actor"], "example-actor");
        assert_eq!(code["access"], "write");
        assert_eq!(code["all_catalogs"], false);
        assert_eq!(code["catalogs"], json!(["main"]));
        assert_eq!(code["default_catalog"], "main");
        assert_eq!(code["state"], "live");
        assert!(code["redeemed_at"].is_null() && code["grant_id"].is_null());
        assert!(code["revoked_at"].is_null());
        let created_at = chrono::DateTime::parse_from_rfc3339(code["created_at"].as_str().unwrap())
            .expect("an RFC 3339 created_at");
        let expires_at = chrono::DateTime::parse_from_rfc3339(code["expires_at"].as_str().unwrap())
            .expect("an RFC 3339 expires_at");
        assert_eq!(expires_at - created_at, TimeDelta::hours(2));
        let (status, listed) =
            send(&test, "GET", "/api/v1/oauth/codes", Some(&keys.admin), None).await;
        assert_eq!(status.as_u16(), 200);
        let text = listed.to_string();
        assert!(!text.contains(&secret));
        assert!(!text.contains("sha256") && !text.contains("secret"));
        assert_eq!(listed["codes"][0]["id"], code["id"]);
        // The server's expiry limit, for the console's choices (issue #270).
        assert_eq!(
            listed["max_expiry_secs"],
            test.app.config().oauth.code_max_expiry.as_secs()
        );
        assert!(listed["max_expiry_secs"].as_u64().unwrap() > 0);
        // The code works on the consent page's lookup.
        let live = codes::find_live(test.app.accounts().executor(), &secret, Utc::now())
            .await
            .unwrap();
        assert_eq!(live.map(|record| record.name), Some("laptop".to_string()));
    }

    #[tokio::test]
    async fn create_refuses_admin_access_all_from_a_scoped_admin_and_long_expiries() {
        let test = app().await;
        let keys = keys(&test).await;
        let post = |body: serde_json::Value| {
            let test = &test;
            let key = keys.admin.clone();
            async move {
                send(test, "POST", "/api/v1/oauth/codes", Some(&key), Some(body))
                    .await
                    .0
                    .as_u16()
            }
        };
        let base = json!({"user": crate::db::TEST_USER, "name": "c", "actor": "example-actor", "access": "read",
                          "catalogs": ["main"]});
        let with = |field: &str, value: serde_json::Value| {
            let mut body = base.clone();
            body[field] = value;
            body
        };

        assert_eq!(post(with("access", json!("admin"))).await, 409);
        assert_eq!(post(with("access", json!("root"))).await, 400);
        assert_eq!(post(with("expires_in", json!("8d"))).await, 409);
        assert_eq!(post(with("expires_in", json!("soon"))).await, 400);
        assert_eq!(post(with("user", json!("nobody"))).await, 404);
        let mut no_user = base.clone();
        no_user.as_object_mut().unwrap().remove("user");
        assert_eq!(post(no_user).await, 422, "a code names its user");
        assert_eq!(post(with("name", json!("bad name"))).await, 409);
        assert_eq!(post(with("catalogs", json!([]))).await, 409);
        assert_eq!(
            post(with("all", json!(true))).await,
            409,
            "all and catalogs"
        );
        assert_eq!(
            post(json!({"user": crate::db::TEST_USER, "name": "c", "actor": "example-actor", "access": "read", "all": true}))
                .await,
            403,
            "a scoped admin cannot mint an all-catalogs code"
        );
        assert_eq!(post(with("catalogs", json!(["other"]))).await, 404);
        assert_eq!(post(with("default_catalog", json!("other"))).await, 404);
        assert_eq!(post(with("surprise", json!(1))).await, 422);
        assert!(codes::list(test.app.accounts().executor())
            .await
            .unwrap()
            .is_empty());
        // An empty `expires_in` means the default.
        assert_eq!(post(with("expires_in", json!(""))).await, 200);
    }

    #[tokio::test]
    async fn a_scoped_admin_sees_and_revokes_only_codes_inside_its_reach() {
        let test = app().await;
        let keys = keys(&test).await;
        let mine = stored(&test, "mine", "main").await.id;
        let theirs = stored(&test, "theirs", "other").await.id;
        let delete = |id: String| {
            let test = &test;
            let key = keys.admin.clone();
            async move {
                send(
                    test,
                    "DELETE",
                    &format!("/api/v1/oauth/codes/{id}"),
                    Some(&key),
                    None,
                )
                .await
            }
        };

        let (_, listed) = send(&test, "GET", "/api/v1/oauth/codes", Some(&keys.admin), None).await;
        let (status, _) = delete(theirs.clone()).await;
        let (revoked, view) = delete(mine.clone()).await;
        let (again, _) = delete(mine.clone()).await;

        let ids: Vec<&str> = listed["codes"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|code| code["id"].as_str())
            .collect();
        assert_eq!(ids, [mine.as_str()]);
        assert_eq!(status.as_u16(), 404);
        assert_eq!(revoked.as_u16(), 200);
        assert_eq!(view["state"], "revoked");
        assert!(view["revoked_at"].is_string());
        assert_eq!(again.as_u16(), 409);
        let (_, stranger_view) = send(
            &test,
            "GET",
            "/api/v1/oauth/codes",
            Some(&keys.stranger),
            None,
        )
        .await;
        assert_eq!(stranger_view["codes"][0]["id"], theirs.as_str());
        assert_eq!(stranger_view["codes"][0]["state"], "live");
    }

    #[tokio::test]
    async fn an_absent_actor_is_the_name_and_a_code_is_reassigned() {
        let test = app().await;
        let keys = keys(&test).await;
        crate::store::users::create(
            test.app.accounts().executor(),
            &crate::store::users::NewUser {
                name: "alice",
                display_name: &crate::labels::DisplayName::default(),
            },
            &AuditActor::cli(),
            Utc::now(),
        )
        .await
        .expect("create alice");
        let body = json!({"user": crate::db::TEST_USER, "name": "tablet", "access": "read",
                          "catalogs": ["main"]});

        let (created, view) = send(
            &test,
            "POST",
            "/api/v1/oauth/codes",
            Some(&keys.admin),
            Some(body),
        )
        .await;
        let uri = format!(
            "/api/v1/oauth/codes/{}/user",
            view["code"]["id"].as_str().expect("an id")
        );
        let (assigned, reassigned) = send(
            &test,
            "PUT",
            &uri,
            Some(&keys.admin),
            Some(json!({"user": "alice"})),
        )
        .await;
        let (unknown, error) = send(
            &test,
            "PUT",
            &uri,
            Some(&keys.admin),
            Some(json!({"user": "nobody"})),
        )
        .await;
        let (missing, _) = send(&test, "PUT", &uri, Some(&keys.admin), Some(json!({}))).await;

        assert_eq!(created.as_u16(), 200, "{view}");
        assert_eq!(view["code"]["actor"], "tablet");
        assert_eq!(view["code"]["user"], crate::db::TEST_USER);
        assert_eq!(assigned.as_u16(), 200, "{reassigned}");
        assert_eq!(reassigned["user"], "alice");
        assert_eq!(unknown.as_u16(), 404);
        assert_eq!(error["error"], "UnknownName");
        assert_eq!(missing.as_u16(), 422);
    }

    /// Sends `method uri` as `key` with `id` in the path and returns the
    /// status and the body with `id` replaced by `ID`, so two ids' answers
    /// compare byte for byte.
    async fn answer_for(
        test: &TestApp,
        key: &str,
        method: &str,
        id: &str,
        tail: &str,
    ) -> (u16, String) {
        let body = (method == "PUT").then(|| json!({"user": crate::db::TEST_USER}));
        let (status, answer) = send(
            test,
            method,
            &format!("/api/v1/oauth/codes/{id}{tail}"),
            Some(key),
            body,
        )
        .await;
        (status.as_u16(), answer.to_string().replace(id, "ID"))
    }

    #[tokio::test]
    async fn a_code_out_of_reach_answers_like_an_unknown_or_nul_id_on_every_per_code_route() {
        let test = app().await;
        let keys = keys(&test).await;
        let root = every_catalog_admin(&test).await;
        let beyond = ["main".to_string(), "other".to_string()];
        let every = stored_with(&test, "every", Grants::All).await.id;
        let wider = stored_with(&test, "wider", Grants::Catalogs(&beyond))
            .await
            .id;
        let theirs = stored(&test, "theirs", "other").await.id;

        for (method, tail) in [("DELETE", ""), ("PUT", "/user")] {
            let unknown = answer_for(&test, &keys.admin, method, "no-such-id", tail).await;
            let nul = answer_for(&test, &keys.admin, method, "no%00such", tail).await;
            assert_eq!(unknown.0, 404, "{method}: {unknown:?}");
            for id in [&every, &wider, &theirs] {
                let refused = answer_for(&test, &keys.admin, method, id, tail).await;
                assert_eq!(refused, unknown, "{method} {id}: same answer as unknown");
            }
            // A NUL is no such code (a 404 like any unknown id), not a 500;
            // its body names its own path, so only the status is compared.
            assert_eq!(nul.0, 404, "{method}: {nul:?}");
        }
        // Nothing the scoped admin attempted landed.
        for code in codes::list(test.app.accounts().executor()).await.unwrap() {
            assert!(code.revoked_at.is_none(), "{} stays live", code.name);
            assert_eq!(code.user.as_deref(), Some(crate::db::TEST_USER));
        }
        // An admin reaching every catalog acts on what the scoped one cannot.
        for id in [&every, &wider, &theirs] {
            let (status, body) = send(
                &test,
                "DELETE",
                &format!("/api/v1/oauth/codes/{id}"),
                Some(&root),
                None,
            )
            .await;
            assert_eq!(status.as_u16(), 200, "{id}: {body}");
            assert_eq!(body["state"], "revoked");
        }
    }

    /// Issue #1249: `GET /oauth/codes` pages like the other credential
    /// listings: `limit` and `next`, every code once and in order across the
    /// pages for an every-catalog admin and for a scoped one (whose pages
    /// skip what it does not manage), and a bad `after` is a 400.
    #[tokio::test]
    async fn the_code_list_pages_with_limit_and_next_for_every_caller() {
        let test = app().await;
        let keys = keys(&test).await;
        let root = every_catalog_admin(&test).await;
        for (name, catalog) in [("a", "main"), ("b", "other"), ("c", "main"), ("d", "other")] {
            stored(&test, name, catalog).await;
        }
        let walk = |key: String| {
            let test = &test;
            async move {
                let mut names = Vec::new();
                let mut after: Option<String> = None;
                for _ in 0..10 {
                    let uri = match &after {
                        None => "/api/v1/oauth/codes?limit=1".to_string(),
                        Some(after) => format!("/api/v1/oauth/codes?limit=1&after={after}"),
                    };
                    let (status, page) = send(test, "GET", &uri, Some(&key), None).await;
                    assert_eq!(status.as_u16(), 200, "{page}");
                    let codes = page["codes"].as_array().unwrap();
                    assert!(codes.len() <= 1, "{page}");
                    names.extend(
                        codes
                            .iter()
                            .map(|code| code["name"].as_str().unwrap().to_string()),
                    );
                    match page["next"].as_str() {
                        Some(next) => after = Some(next.to_string()),
                        None => return names,
                    }
                }
                panic!("the pages never ended");
            }
        };

        let everything = walk(root.clone()).await;
        let scoped = walk(keys.admin.clone()).await;
        let (whole_status, whole) =
            send(&test, "GET", "/api/v1/oauth/codes", Some(&root), None).await;
        let (bad, _) = send(
            &test,
            "GET",
            "/api/v1/oauth/codes?after=not-a-cursor",
            Some(&root),
            None,
        )
        .await;

        let mut sorted = everything.clone();
        sorted.sort();
        assert_eq!(sorted, ["a", "b", "c", "d"]);
        let mut scoped_sorted = scoped.clone();
        scoped_sorted.sort();
        assert_eq!(scoped_sorted, ["a", "c"]);
        // One page of the default size is the whole list, with no `next`.
        assert_eq!(whole_status.as_u16(), 200);
        assert!(whole.get("next").is_none(), "{whole}");
        let whole_names: Vec<&str> = whole["codes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|code| code["name"].as_str().unwrap())
            .collect();
        assert_eq!(whole_names, everything);
        assert_eq!(bad.as_u16(), 400);
    }

    #[tokio::test]
    async fn listings_hold_what_the_caller_manages_in_the_unchanged_shape() {
        let test = app().await;
        let keys = keys(&test).await;
        let root = every_catalog_admin(&test).await;
        let beyond = ["main".to_string(), "other".to_string()];
        stored_with(&test, "every", Grants::All).await;
        stored_with(&test, "wider", Grants::Catalogs(&beyond)).await;
        stored(&test, "mine", "main").await;
        stored(&test, "theirs", "other").await;
        let now = Utc::now();
        let stored_codes = codes::list(test.app.accounts().executor()).await.unwrap();
        let expect = |keep: &dyn Fn(&codes::SignInCodeRecord) -> bool| {
            let views: Vec<_> = stored_codes
                .iter()
                .filter(|code| keep(code))
                .cloned()
                .map(|code| super::SignInCodeView::new(code, now))
                .collect();
            serde_json::to_value(views).unwrap()
        };

        let (_, scoped) = send(&test, "GET", "/api/v1/oauth/codes", Some(&keys.admin), None).await;
        let (_, stranger) = send(
            &test,
            "GET",
            "/api/v1/oauth/codes",
            Some(&keys.stranger),
            None,
        )
        .await;
        let (_, everything) = send(&test, "GET", "/api/v1/oauth/codes", Some(&root), None).await;

        // `state` depends on the clock only past expiry, which is an hour off.
        assert_eq!(scoped["codes"], expect(&|code| code.name == "mine"));
        assert_eq!(stranger["codes"], expect(&|code| code.name == "theirs"));
        assert_eq!(everything["codes"], expect(&|_| true));
        assert_eq!(everything["codes"].as_array().unwrap().len(), 4);
        assert!(scoped["max_expiry_secs"].is_u64());
        let first = &everything["codes"][0];
        let fields: Vec<&str> = first
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            fields,
            [
                "id",
                "name",
                "actor",
                "access",
                "all_catalogs",
                "catalogs",
                "default_catalog",
                "state",
                "created_at",
                "expires_at",
                "redeemed_at",
                "grant_id",
                "revoked_at",
                "user"
            ]
        );
    }
}
