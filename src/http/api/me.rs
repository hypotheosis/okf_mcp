//! `/api/v1/me/...` (spec "Self-service"): what a signed-in person does for
//! themselves. They manage their own keys and OAuth grants, change their
//! password, manage their passkeys and linked identities, and see their
//! sessions, recent sign-ins, teams and ceiling, and delete their own
//! account after re-authenticating (`DELETE /me`, issue #355).
//!
//! Access:
//! - every route but `GET /me` needs a console session
//!   ([`CredentialKind::Session`]); a bearer key or OAuth token is a 403,
//!   since a key must not mint keys for itself;
//! - `GET /me` and `GET /me/ceiling` also answer a key that belongs to a
//!   user;
//! - a route acts only on the session user's own rows: anyone else's key,
//!   grant, passkey, identity or session is a 404, like an unknown id.
//!
//! Self-issued keys (Decisions 3 and 4) are never admin or reporters, name
//! their catalogs, stay within the ceiling, the key limit and the lifetime
//! limit, and belong to the signed-in user. Each refusal is a 422
//! [`OkfError::LimitExceeded`] naming the limit.

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, patch, put};
use axum::{Extension, Json, Router};
use chrono::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize};

use crate::app::App;
use crate::auth::{CredentialKind, Principal};
use crate::cache::directory::{cursor_of, page_size, parse_cursor};
use crate::clock::format_timestamp;
use crate::error::OkfError;
use crate::http::api::keys::{key_page, parse_access, CreatedKeyView, KeyView};
use crate::http::api::paging::{CredentialPageQuery, Paged};
use crate::http::api::people::DisplayNameBody;
use crate::http::console_session::{append_all, clear_cookie, ConsoleSession};
use crate::http::oidc as oidc_http;
use crate::http::passkeys::{self as passkeys_http, passkey_name};
use crate::http::signin::notify_method_added;
use crate::http::AppError;
use crate::labels::{team_label, user_label, DisplayName};
use crate::store::audit::AuditActor;
use crate::store::ceiling::{self, within_ceiling, Ceiling};
use crate::store::keys::{
    self as key_rows, Access, CatalogGrant, Grants, KeyKind, KeyRecord, NewKey,
};
use crate::store::oauth::{consents, grant_edit};
use crate::store::passwords::{self, NewPassword, SessionChange, SignInOutcome};
use crate::store::{identities, passkeys, sign_in_events, teams, user_sessions, users};
use crate::telemetry::subscriber::split_event;
use webauthn_rs::prelude::PublicKeyCredential;

/// How many recent sign-ins `GET /me/sign-ins` and the admin's
/// `GET /users/{name}/sign-ins` show.
pub(crate) const RECENT_SIGN_INS: i64 = 50;

/// The signed-in user a self-service request acts for.
// `Copy`: two borrowed strings, cheap to pass by value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SessionUser<'a> {
    /// `users.id`, which rows reference.
    id: &'a str,
    /// The user's name, which the store's by-name functions take.
    name: &'a str,
}

/// The session user behind `principal`.
///
/// # Arguments
/// * `principal` - the caller, from `require_principal`.
///
/// # Returns
/// The user's id and name.
///
/// # Errors
/// [`OkfError::Forbidden`] for a bearer key or OAuth token.
#[tracing::instrument(level = "trace", skip_all)]
fn session_user(principal: &Principal) -> Result<SessionUser<'_>, OkfError> {
    // A tuple match checks both at once; every combination is listed, so a
    // new credential kind fails to compile here until someone decides.
    match (&principal.kind, principal.user.as_deref()) {
        (CredentialKind::Session { user_id }, Some(name)) => Ok(SessionUser { id: user_id, name }),
        (
            CredentialKind::ApiKey | CredentialKind::OAuth { .. } | CredentialKind::Session { .. },
            _,
        ) => Err(needs_session()),
    }
}

/// The 403 for a self-service route called with a key or an OAuth token.
#[tracing::instrument(level = "trace", skip_all)]
fn needs_session() -> OkfError {
    OkfError::Forbidden {
        reason: "this needs a console session: sign in at /signin \
                 (a key cannot manage keys for itself)"
            .to_string(),
    }
}

/// The session user behind `principal`, and the console session the
/// request came with (for routes that act on "the other sessions").
///
/// # Arguments
/// * `principal` - the caller, from `require_principal`.
/// * `session` - the request's [`ConsoleSession`] extension, if any.
///
/// # Returns
/// The user and the session.
///
/// # Errors
/// [`OkfError::Forbidden`] for a bearer key or OAuth token.
#[tracing::instrument(level = "trace", skip_all)]
fn session_and_user(
    principal: &Principal,
    session: Option<Extension<ConsoleSession>>,
) -> Result<(SessionUser<'_>, ConsoleSession), OkfError> {
    let user = session_user(principal)?;
    // `Option<Extension<T>>` is `None` when the middleware put no such
    // extension in the request; a session principal always has one.
    let Some(Extension(session)) = session else {
        return Err(needs_session());
    };
    Ok((user, session))
}

/// One catalog of a ceiling.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct CeilingEntry {
    /// The catalog's name.
    pub catalog: String,
    /// `read` or `write`.
    pub access: &'static str,
}

/// A ceiling as the API shows it: one entry per catalog, by name.
///
/// # Arguments
/// * `ceiling` - the user's ceiling.
///
/// # Returns
/// The entries, sorted by catalog (a `BTreeMap` iterates in key order).
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) fn ceiling_view(ceiling: Ceiling) -> Vec<CeilingEntry> {
    ceiling
        .into_iter()
        .map(|(catalog, access)| CeilingEntry {
            catalog,
            access: access.as_str(),
        })
        .collect()
}

/// `GET /me`'s answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct AccountView {
    /// The user's name.
    pub user: String,
    /// The user's stable opaque subject.
    pub user_id: String,
    /// Free text, possibly empty.
    pub display_name: String,
    /// What people are shown for the user: its display name, else its
    /// email's local part (see [`user_label`]).
    pub label: String,
    /// Where setup, reset and notice mail goes.
    pub email: Option<String>,
    /// An admin user (its console session acts as an admin).
    pub admin: bool,
    /// Whether a password is set.
    pub has_password: bool,
    /// The user's teams, sorted, its personal team included.
    pub teams: Vec<String>,
    /// The teams the user owns, sorted, its personal team included: whose
    /// audit log its console session can read (`GET /audit?team=`).
    pub owned_teams: Vec<String>,
    /// The same teams with what the account page needs to rename them,
    /// sorted by name like `owned_teams`.
    pub owned_team_details: Vec<OwnedTeamView>,
    /// The highest level its self-issued credentials may have on any
    /// catalog (`read` or `write`), or `None` when its ceiling reaches no
    /// catalog. The ceiling itself is paged: `GET /me/ceiling` (issue #736).
    pub ceiling_access: Option<&'static str>,
    /// Whether the caller is a console session (`false` for a key).
    pub session: bool,
    /// Whether password sign-in is on (the `password_sign_in` setting), so
    /// the account page can say why a password does not sign in.
    pub password_sign_in: bool,
    /// The self-issued key limits, so My keys can offer only what the API
    /// accepts.
    pub limits: AccountLimits,
}

/// One team the user owns, with what its editor shows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct OwnedTeamView {
    /// The team's name.
    pub name: String,
    /// Its stored display name, empty when unset: what the editor holds.
    pub display_name: String,
    /// What people are shown for it.
    pub label: String,
    /// Whether it is the user's personal team, whose label follows the
    /// user and which cannot be renamed.
    pub personal: bool,
}

/// The self-issued key limits (the policy settings).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct AccountLimits {
    /// The most live self-issued keys (`max_keys_per_user`).
    pub max_keys_per_user: u32,
    /// The longest expiry in seconds (`max_key_lifetime`), or `None` for no
    /// limit. Seconds, so the console needs no duration parser.
    pub max_key_lifetime_secs: Option<u64>,
}

/// `GET /me/ceiling`'s answer: one page of the caller's ceiling.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct CeilingListing {
    /// The page's catalogs, in byte order of their names.
    pub ceiling: Vec<CeilingEntry>,
    /// The `after` of the next page; absent on the last page.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next: Option<String>,
}

/// `GET /me/ceiling`'s query.
#[derive(Debug, Deserialize)]
pub(crate) struct CeilingQuery {
    /// Only the catalogs whose names start with this (lowercased, trimmed);
    /// absent or empty for every catalog. One no name can start with
    /// matches nothing.
    prefix: Option<String>,
    /// The `next` of the previous page; absent or empty for the first.
    after: Option<String>,
    /// The page size: default 100, at most 1000 (a larger one is cut).
    limit: Option<u32>,
}

/// `GET /me/keys`' answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct OwnKeys {
    /// One page of the user's API keys, revoked ones included.
    pub keys: Vec<KeyView>,
    /// The user's ceiling on the catalogs of the live self-issued keys of
    /// this page (catalog to `read` or `write`; a catalog left out is
    /// outside it), for the cap notes (issue #736: never the whole ceiling).
    pub ceiling: BTreeMap<String, &'static str>,
    /// The `after` of the next page; absent on the last page.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next: Option<String>,
}

/// `GET /me/grants`' answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct OwnGrants {
    /// One page of the user's OAuth grants, revoked ones included.
    pub grants: Vec<KeyView>,
    /// The user's ceiling on the catalogs of the live self-issued grants of
    /// this page, as [`OwnKeys::ceiling`].
    pub ceiling: BTreeMap<String, &'static str>,
    /// The `after` of the next page; absent on the last page.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next: Option<String>,
}

/// One remembered OAuth client, as `GET /me/consents` shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct ConsentView {
    /// Its opaque id (the `{id}` of `DELETE /me/consents/{id}`).
    pub id: String,
    /// The client's name, if it gave one.
    pub client_name: Option<String>,
    /// The client's host.
    pub client_host: String,
    /// The catalogs the user approved, each `read` or `write`.
    pub catalogs: BTreeMap<String, &'static str>,
    /// The approved default catalog, if any.
    pub default_catalog: Option<String>,
    /// When the user approved it.
    pub created_at: String,
    /// When it was last used.
    pub last_used_at: String,
}

impl From<consents::ConsentView> for ConsentView {
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(
            uninstrumented_fn,
            reason = "trivial accessor or conversion: returns or maps a value, a span would record nothing new"
        )
    )]
    fn from(view: consents::ConsentView) -> Self {
        // Destructured, so a new field fails to compile here until someone
        // decides whether the API shows it.
        let consents::ConsentView {
            id,
            client_name,
            client_host,
            levels,
            default_catalog,
            created_at,
            last_used_at,
        } = view;
        Self {
            id,
            client_name,
            client_host,
            catalogs: levels
                .into_iter()
                .map(|(catalog, access)| (catalog, access.as_str()))
                .collect(),
            default_catalog,
            created_at: format_timestamp(created_at),
            last_used_at: format_timestamp(last_used_at),
        }
    }
}

/// `GET /me/consents`' answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct OwnConsents {
    /// The user's remembered clients, most recently used first (at most
    /// [`consents::LIST_LIMIT`]).
    pub consents: Vec<ConsentView>,
}

/// One passkey, never its public key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct PasskeyView {
    /// Its credential id, unpadded base64url (the `{id}` of the other routes).
    pub id: String,
    /// The name its owner gave it.
    pub name: String,
    /// When it was registered.
    pub created_at: String,
    /// When it last signed in.
    pub last_used_at: Option<String>,
}

impl From<passkeys::PasskeyInfo> for PasskeyView {
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(
            uninstrumented_fn,
            reason = "trivial accessor or conversion: returns or maps a value, a span would record nothing new"
        )
    )]
    fn from(info: passkeys::PasskeyInfo) -> Self {
        // Destructured, so a new field fails to compile here until someone
        // decides whether the API shows it.
        let passkeys::PasskeyInfo {
            id,
            name,
            created_at,
            last_used_at,
        } = info;
        Self {
            id,
            name,
            created_at: format_timestamp(created_at),
            last_used_at: last_used_at.map(format_timestamp),
        }
    }
}

/// `GET /me/passkeys`' answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct PasskeyList {
    /// The user's passkeys, oldest first.
    pub passkeys: Vec<PasskeyView>,
}

/// One linked OIDC identity, never its subject.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct IdentityView {
    /// The provider's id (the `{provider}` of the unlink route).
    pub provider: String,
    /// The provider's email when it was linked (may be empty).
    pub email_at_link: String,
    /// When it was linked.
    pub created_at: String,
    /// When it last signed in.
    pub last_used_at: Option<String>,
}

impl From<identities::IdentityInfo> for IdentityView {
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(
            uninstrumented_fn,
            reason = "trivial accessor or conversion: returns or maps a value, a span would record nothing new"
        )
    )]
    fn from(info: identities::IdentityInfo) -> Self {
        let identities::IdentityInfo {
            provider,
            email_at_link,
            created_at,
            last_used_at,
        } = info;
        Self {
            provider,
            email_at_link,
            created_at: format_timestamp(created_at),
            last_used_at: last_used_at.map(format_timestamp),
        }
    }
}

/// A configured OIDC provider, never its secret.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct ProviderView {
    /// The provider's id (the `{provider}` of the link and unlink routes).
    pub id: String,
    /// Its button label.
    pub label: String,
}

/// `GET /me/identities`' answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct IdentityList {
    /// The user's identities, by provider.
    pub identities: Vec<IdentityView>,
    /// Every configured provider, for the account page's Link buttons.
    pub providers: Vec<ProviderView>,
}

/// One console session, never its id or CSRF token.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct SessionView {
    /// The first 12 hex characters of the stored hash: enough to revoke
    /// it, never enough to sign in.
    pub id_prefix: String,
    /// When it started.
    pub created_at: String,
    /// When it was last used (to the minute).
    pub last_seen_at: String,
    /// The address it started from, if known.
    pub ip: Option<String>,
    /// The browser it started in.
    pub user_agent: String,
    /// Whether it is the session making this request.
    pub current: bool,
}

impl From<user_sessions::SessionInfo> for SessionView {
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(
            uninstrumented_fn,
            reason = "trivial accessor or conversion: returns or maps a value, a span would record nothing new"
        )
    )]
    fn from(info: user_sessions::SessionInfo) -> Self {
        let user_sessions::SessionInfo {
            id_prefix,
            created_at,
            last_seen_at,
            ip,
            user_agent,
            current,
        } = info;
        Self {
            id_prefix,
            created_at: format_timestamp(created_at),
            last_seen_at: format_timestamp(last_seen_at),
            // `IpAddr` prints as `192.0.2.1` or an IPv6 literal.
            ip: ip.map(|address| address.to_string()),
            user_agent,
            current,
        }
    }
}

/// A list of sessions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct SessionList {
    /// The sessions, most recently used first.
    pub sessions: Vec<SessionView>,
}

/// One sign-in attempt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct SignInView {
    /// `password`, `passkey`, `oidc` or `setup`.
    pub method: &'static str,
    /// `ok`, `failed` or `locked`.
    pub outcome: &'static str,
    /// The address it came from, if known.
    pub ip: Option<String>,
    /// When it happened.
    pub at: String,
}

impl From<sign_in_events::SignInEvent> for SignInView {
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(
            uninstrumented_fn,
            reason = "trivial accessor or conversion: returns or maps a value, a span would record nothing new"
        )
    )]
    fn from(event: sign_in_events::SignInEvent) -> Self {
        let sign_in_events::SignInEvent {
            method,
            outcome,
            ip,
            at,
        } = event;
        Self {
            method: method.as_str(),
            outcome: outcome.as_str(),
            ip: ip.map(|address| address.to_string()),
            at: format_timestamp(at),
        }
    }
}

/// A list of sign-in attempts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct SignInList {
    /// Newest first.
    pub sign_ins: Vec<SignInView>,
}

/// One catalog and level in `POST /me/keys`' body.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct CatalogLevelBody {
    /// The catalog's name.
    pub catalog: String,
    /// `read` or `write` (`admin` is refused as over the ceiling).
    pub access: String,
}

/// `POST /me/keys`' body. There is no `all` and no `maintenance_report`:
/// `deny_unknown_fields` makes either a 422.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateKeyBody {
    /// Grouping name, `[A-Za-z0-9._-]+`.
    name: String,
    /// The catalogs, each with its level.
    catalogs: Vec<CatalogLevelBody>,
    /// The default catalog (empty or absent: none); must be one of `catalogs`.
    default_catalog: Option<String>,
    /// The actor (empty or absent: the name).
    actor: Option<String>,
    /// RFC 3339 expiry (empty or absent: the lifetime limit, or none).
    expires_at: Option<String>,
}

/// `PUT /me/grants/{id}/catalogs`' body: the catalogs the grant is to reach
/// from now on, each with its level. A catalog left out is removed.
/// `deny_unknown_fields` makes any other field a 422.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SetGrantCatalogsBody {
    /// The catalogs, each with `read` or `write`.
    catalogs: Vec<CatalogLevelBody>,
}

/// The rename bodies of `PATCH /me/keys/{id}` and `PATCH /me/passkeys/{id}`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RenameBody {
    /// The new name.
    name: String,
}

/// `PUT /me/password`'s body.
// `Debug` by hand (Python's `__repr__`): neither password may reach a log
// line.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PasswordBody {
    /// The password now set; required when there is one.
    current_password: Option<String>,
    /// The new password (12 to 1024 characters, not a common one).
    new_password: String,
    /// Keep the user's other sessions (default: end them).
    #[serde(default)]
    keep_sessions: bool,
}

impl std::fmt::Debug for PasswordBody {
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(
            uninstrumented_fn,
            reason = "Display/Debug impl: runs while the subscriber formats an event"
        )
    )]
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PasswordBody")
            .field("current_password", &"<redacted>")
            .field("new_password", &"<redacted>")
            .field("keep_sessions", &self.keep_sessions)
            .finish()
    }
}

/// `DELETE /me`'s body: exactly one way to confirm it is the person.
// `Debug` by hand: the password may not reach a log line.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DeleteAccountBody {
    /// The current password.
    #[serde(default)]
    password: Option<String>,
    /// The browser's answer to `POST /me/passkeys/confirm/start`.
    #[serde(default)]
    passkey: Option<PublicKeyCredential>,
    /// `true`: the provider re-authentication this session finished
    /// (`POST /me/identities/{provider}/reauth`, then the provider's
    /// callback), taken once.
    #[serde(default)]
    oidc_reauth: Option<bool>,
}

impl std::fmt::Debug for DeleteAccountBody {
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(
            uninstrumented_fn,
            reason = "Display/Debug impl: runs while the subscriber formats an event"
        )
    )]
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("DeleteAccountBody")
            .field("password", &self.password.as_ref().map(|_| "<redacted>"))
            .field("passkey", &self.passkey.as_ref().map(|_| "<assertion>"))
            .field("oidc_reauth", &self.oidc_reauth)
            .finish()
    }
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
        .route(
            "/me",
            get(account).patch(update_account).delete(delete_account),
        )
        .route("/me/ceiling", get(own_ceiling))
        .route("/me/keys", get(list_keys).post(create_key))
        .route("/me/keys/{id}", patch(rename_key).delete(revoke_key))
        .route("/me/grants", get(list_grants))
        .route("/me/grants/{id}", delete(revoke_grant))
        .route("/me/grants/{id}/catalogs", put(set_grant_catalogs))
        .route("/me/consents", get(list_consents))
        .route("/me/consents/{id}", delete(forget_consent))
        .route("/me/password", put(change_password))
        .route("/me/passkeys", get(list_passkeys))
        .route(
            "/me/passkeys/{id}",
            patch(rename_passkey).delete(remove_passkey),
        )
        .route("/me/identities", get(list_identities))
        .route("/me/identities/{provider}", delete(unlink_identity))
        .route("/me/sessions", get(list_sessions))
        .route("/me/sessions/{id_prefix}", delete(revoke_session))
        .route("/me/sign-ins", get(list_sign_ins))
}

/// The levels a create body asks for, by catalog.
///
/// # Arguments
/// * `entries` - the body's `catalogs`.
///
/// # Returns
/// Each catalog's level.
///
/// # Errors
/// [`OkfError::InvalidPath`] (400) for no catalogs, a catalog given twice,
/// or an unknown level.
#[tracing::instrument(level = "debug", skip_all)]
pub(super) fn requested_levels(
    entries: &[CatalogLevelBody],
) -> Result<BTreeMap<String, Access>, OkfError> {
    if entries.is_empty() {
        return Err(OkfError::InvalidPath {
            path: "catalogs".to_string(),
            reason: "name at least one catalog".to_string(),
        });
    }
    let mut levels = BTreeMap::new();
    for entry in entries {
        let access = parse_access(&entry.access)?;
        // `insert` returns the value it replaced, like `dict.setdefault`
        // inverted: `Some` means the catalog was already there.
        if levels.insert(entry.catalog.clone(), access).is_some() {
            return Err(OkfError::InvalidPath {
                path: "catalogs".to_string(),
                reason: format!("{:?} is given twice", entry.catalog),
            });
        }
    }
    Ok(levels)
}

/// A new self-issued key's expiry.
///
/// # Arguments
/// * `requested` - the body's `expires_at` (RFC 3339; empty means none).
/// * `max_lifetime` - the `max_key_lifetime` setting.
/// * `now` - the server clock.
///
/// # Returns
/// The requested expiry; with none requested, `now + max_lifetime` when the
/// setting is set, else no expiry.
///
/// # Errors
/// [`OkfError::InvalidPath`] (400) for a malformed or past time;
/// [`OkfError::LimitExceeded`] with `limit: "max_key_lifetime"` past the limit.
#[tracing::instrument(level = "debug", skip_all)]
pub(super) fn key_expiry(
    requested: Option<&str>,
    max_lifetime: Option<std::time::Duration>,
    now: DateTime<Utc>,
) -> Result<Option<DateTime<Utc>>, OkfError> {
    // `transpose` turns `Option<Result<T, E>>` into `Result<Option<T>, E>`,
    // so `?` can apply to the parse only when there was something to parse.
    let requested = requested
        .filter(|text| !text.is_empty())
        .map(|text| {
            DateTime::parse_from_rfc3339(text)
                .map(|at| at.with_timezone(&Utc))
                .map_err(|_| OkfError::InvalidPath {
                    path: "expires_at".to_string(),
                    reason: format!("must be an RFC 3339 time, not {text:?}"),
                })
        })
        .transpose()?;
    if requested.is_some_and(|at| at <= now) {
        return Err(OkfError::InvalidPath {
            path: "expires_at".to_string(),
            reason: "must be in the future".to_string(),
        });
    }
    // `None` when the setting is unset, or too large to represent as a
    // date: either way there is no limit.
    let latest = max_lifetime
        .and_then(|max| TimeDelta::from_std(max).ok())
        .and_then(|max| now.checked_add_signed(max));
    match (requested, latest) {
        (Some(at), Some(latest)) if at > latest => Err(OkfError::LimitExceeded {
            limit: "max_key_lifetime",
            reason: format!(
                "a new key may live until {} at the latest",
                format_timestamp(latest)
            ),
        }),
        (Some(at), _) => Ok(Some(at)),
        (None, latest) => Ok(latest),
    }
}

/// The user's own credential of `kind` with this id.
///
/// # Arguments
/// * `app` - the application.
/// * `user` - the session user.
/// * `kind` - an API key or an OAuth grant.
/// * `id` - the credential's id.
///
/// # Returns
/// Its record.
///
/// # Errors
/// [`OkfError::NotFound`] for an unknown id or another user's credential
/// (worded alike); [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all)]
async fn own(
    app: &App,
    user: SessionUser<'_>,
    kind: KeyKind,
    id: &str,
) -> Result<KeyRecord, OkfError> {
    // One row by id (issue #741), then the same ownership check as before:
    // an unknown id and another user's credential answer alike.
    key_rows::record_by_id(app.accounts().executor(), id)
        .await?
        .map(|credential| credential.record)
        .filter(|record| record.kind == kind && record.user_id.as_deref() == Some(user.id))
        .ok_or_else(|| OkfError::NotFound {
            path: format!(
                "me/{}/{id}",
                if kind == KeyKind::Key {
                    "keys"
                } else {
                    "grants"
                }
            ),
        })
}

/// The user's ceiling on the catalogs its live self-issued credentials
/// name (issue #736): what the console's cap notes compare their levels
/// with, read for those catalogs only ([`ceiling::ceiling_in`]).
///
/// # Arguments
/// * `app` - the application.
/// * `user` - the session user.
/// * `credentials` - the user's keys or grants, as listed.
///
/// # Returns
/// Catalog name to `read` or `write`; a named catalog outside the ceiling
/// is left out.
///
/// # Errors
/// [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all)]
async fn credentials_ceiling(
    app: &App,
    user: SessionUser<'_>,
    credentials: &[KeyView],
) -> Result<BTreeMap<String, &'static str>, OkfError> {
    // A `BTreeSet` drops the names several credentials share.
    let names: Vec<String> = credentials
        .iter()
        .filter(|view| view.self_issued && view.revoked_at.is_none())
        .flat_map(|view| view.catalog_access.keys().cloned())
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect();
    if names.is_empty() {
        return Ok(BTreeMap::new());
    }
    // `&mut *` borrows the pooled connection, returned when the statement ends.
    let ceiling = ceiling::ceiling_in(
        &mut *app
            .accounts()
            .executor()
            .acquire()
            .await
            .map_err(OkfError::from)?,
        user.id,
        &names,
    )
    .await?;
    Ok(ceiling
        .into_iter()
        .map(|(catalog, access)| (catalog, access.as_str()))
        .collect())
}

/// `GET /me/ceiling?prefix=&after=&limit=`: one page of the caller's
/// ceiling (issue #736), the catalogs whose names start with `prefix`, in
/// byte order. A session's user, or the user a key belongs to, as for
/// `GET /me`. Each page is one bounded read ([`ceiling::page`]): the whole
/// ceiling is never read.
///
/// # Errors
/// 400 for a malformed `after`; 404 for a credential that belongs to no
/// user; 500 for a database failure.
#[tracing::instrument(level = "debug", skip_all)]
async fn own_ceiling(
    State(app): State<Arc<App>>,
    Extension(principal): Extension<Arc<Principal>>,
    Query(query): Query<CeilingQuery>,
) -> Result<Json<CeilingListing>, AppError> {
    // First, so a malformed cursor is refused before anything else is read.
    let after = parse_cursor(query.after.as_deref())?;
    let Some(user_id) = principal.user_id.as_deref() else {
        return Err(OkfError::NotFound {
            path: "me".to_string(),
        }
        .into());
    };
    let prefix = query
        .prefix
        .as_deref()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let page = ceiling::page(
        app.accounts().executor(),
        user_id,
        &prefix,
        after.as_deref(),
        page_size(query.limit),
    )
    .await?;
    Ok(Json(CeilingListing {
        ceiling: ceiling_view(page.entries),
        next: page.next.as_deref().map(cursor_of),
    }))
}

/// One page of the credentials of `kind` belonging to the user, in the
/// store's order (issue #1081).
///
/// # Arguments
/// * `app` - the application.
/// * `user` - the session user.
/// * `kind` - API keys or OAuth grants.
/// * `query` - the request's `after` and `limit`.
///
/// # Returns
/// Their views, revoked ones included, and the cursor of the page after.
///
/// # Errors
/// [`OkfError::InvalidPath`] (400, naming `after`) for a malformed cursor;
/// [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all)]
async fn owned(
    app: &App,
    user: SessionUser<'_>,
    kind: KeyKind,
    query: &CredentialPageQuery,
) -> Result<Paged<KeyView>, OkfError> {
    let after = key_rows::KeyCursor::parse(query.after.as_deref())?;
    let page = key_page(
        app,
        key_rows::KeyFilter {
            user_id: Some(user.id),
            kind: Some(kind),
            ..Default::default()
        },
        query.size(),
        after,
        |_| true,
    )
    .await?;
    Ok(Paged {
        items: page.items.into_iter().map(KeyView::from).collect(),
        next: page.next,
    })
}

/// `GET /me`: the account behind the caller: a session's user, or the user
/// a key belongs to.
///
/// # Errors
/// 404 for a key that belongs to no user; 500 for a database failure.
#[tracing::instrument(level = "debug", skip_all)]
async fn account(
    State(app): State<Arc<App>>,
    Extension(principal): Extension<Arc<Principal>>,
) -> Result<Json<AccountView>, AppError> {
    Ok(Json(account_view(&app, &principal).await?))
}

/// The account behind `principal`, as `GET /me` and `PATCH /me` answer.
///
/// # Arguments
/// * `app` - the application.
/// * `principal` - the caller.
///
/// # Errors
/// [`OkfError::NotFound`] for a credential that belongs to no user;
/// [`OkfError::Database`] for a failed read.
#[tracing::instrument(level = "debug", skip_all)]
async fn account_view(app: &App, principal: &Principal) -> Result<AccountView, OkfError> {
    let (Some(name), Some(user_id)) = (principal.user.as_deref(), principal.user_id.as_deref())
    else {
        return Err(OkfError::NotFound {
            path: "me".to_string(),
        });
    };
    let owned_teams = teams::owned(app.accounts().executor(), user_id);
    // The ceiling's highest level only: two bounded reads, never the
    // whole ceiling (issue #736).
    let ceiling_access = ceiling::top_level(app.accounts().executor(), user_id);
    // `try_join!` runs the three reads at once (as `asyncio.gather` would)
    // and returns the first error, if any.
    let (record, ceiling_access, owned) = tokio::try_join!(
        users::find(app.accounts().executor(), name),
        ceiling_access,
        owned_teams,
    )?;
    if record.id != user_id {
        return Err(OkfError::NotFound {
            path: "me".to_string(),
        });
    }
    let policy = app.settings();
    let label = user_label(&record.display_name, record.email.as_deref());
    let owned_teams = owned.iter().map(|team| team.name.clone()).collect();
    let owned_team_details = owned
        .into_iter()
        .map(|team| OwnedTeamView {
            // A personal team is named after its (only) owner: this user.
            label: team_label(&team.display_name, team.personal.then_some(label.as_str())),
            name: team.name,
            display_name: team.display_name,
            personal: team.personal,
        })
        .collect();
    Ok(AccountView {
        user: record.name,
        user_id: record.id,
        display_name: record.display_name,
        label,
        email: record.email,
        admin: record.is_admin,
        has_password: record.has_password,
        teams: record.teams,
        owned_teams,
        owned_team_details,
        ceiling_access: ceiling_access.map(Access::as_str),
        session: matches!(principal.kind, CredentialKind::Session { .. }),
        password_sign_in: policy.password_sign_in,
        limits: AccountLimits {
            max_keys_per_user: policy.max_keys_per_user,
            max_key_lifetime_secs: policy.max_key_lifetime.map(|lifetime| lifetime.as_secs()),
        },
    })
}

/// `PATCH /me`: sets the caller's own display name; the labels show it at
/// once (the write's own change messages are applied before the answer).
///
/// # Returns
/// The account as it now is.
///
/// # Errors
/// 404 for a credential that belongs to no user (as `GET /me`); 403 for a
/// bearer key or OAuth token, which cannot act as the person; 422 for a
/// refused display name or a body that is not exactly `display_name`; 500
/// for a database failure.
#[tracing::instrument(level = "debug", skip_all)]
async fn update_account(
    State(app): State<Arc<App>>,
    audit: crate::store::audit::AuditActor,
    Extension(principal): Extension<Arc<Principal>>,
    Json(body): Json<DisplayNameBody>,
) -> Result<Json<AccountView>, AppError> {
    // The 404 first, as `GET /me` answers a credential without a user.
    if principal.user.is_none() {
        return Err(OkfError::NotFound {
            path: "me".to_string(),
        }
        .into());
    }
    let user = session_user(&principal)?;
    let display_name = DisplayName::parse(&body.display_name)?;
    let Some(user_id) = principal.user_id.as_deref() else {
        return Err(OkfError::NotFound {
            path: "me".to_string(),
        }
        .into());
    };
    users::set_own_display_name(
        app.accounts().executor(),
        user.name,
        user_id,
        &display_name,
        &audit,
        app.clock().now(),
    )
    .await?;
    Ok(Json(account_view(&app, &principal).await?))
}

/// `GET /me/keys?after=&limit=`: one page of the user's API keys, with
/// `next` while more follow (issue #1081).
///
/// # Errors
/// 403 for a bearer caller; 400 for a malformed `after`; 500 for a database
/// failure.
#[tracing::instrument(level = "debug", skip_all)]
async fn list_keys(
    State(app): State<Arc<App>>,
    Extension(principal): Extension<Arc<Principal>>,
    Query(query): Query<CredentialPageQuery>,
) -> Result<Json<OwnKeys>, AppError> {
    let user = session_user(&principal)?;
    let Paged { items: keys, next } = owned(&app, user, KeyKind::Key, &query).await?;
    let ceiling = credentials_ceiling(&app, user, &keys).await?;
    Ok(Json(OwnKeys {
        keys,
        ceiling,
        next,
    }))
}

/// `POST /me/keys`: creates a self-issued key and returns its secret, once.
///
/// # Errors
/// 403 for a bearer caller; 400 for no catalogs, a repeated catalog, an
/// unknown level or a bad expiry; 409 for a bad or taken name or a default
/// catalog that is not granted; 422 above the ceiling, past the key limit
/// or the lifetime limit, or for an unknown body field such as `all`.
#[tracing::instrument(level = "debug", skip_all)]
async fn create_key(
    State(app): State<Arc<App>>,
    audit: crate::store::audit::AuditActor,
    Extension(principal): Extension<Arc<Principal>>,
    Json(body): Json<CreateKeyBody>,
) -> Result<Json<CreatedKeyView>, AppError> {
    let user = session_user(&principal)?;
    let levels = requested_levels(&body.catalogs)?;
    // The ceiling on the requested catalogs only (issue #728):
    // `within_ceiling` looks up nothing else.
    let requested: Vec<String> = levels.keys().cloned().collect();
    // `&mut *` borrows the pooled connection, returned when the statement ends.
    let ceiling = ceiling::ceiling_in(
        &mut *app
            .accounts()
            .executor()
            .acquire()
            .await
            .map_err(OkfError::from)?,
        user.id,
        &requested,
    )
    .await?;
    within_ceiling(&levels, &ceiling)?;
    let now = app.clock().now();
    // The cached policy (Task 5), not a query per request.
    let policy = app.settings();
    let expires_at = key_expiry(body.expires_at.as_deref(), policy.max_key_lifetime, now)?;
    let default_catalog = body
        .default_catalog
        .as_deref()
        .filter(|name| !name.is_empty());
    let actor = body
        .actor
        .as_deref()
        .map(str::trim)
        .filter(|actor| !actor.is_empty())
        .unwrap_or(&body.name);
    let names: Vec<String> = levels.keys().cloned().collect();
    let grants: Vec<CatalogGrant> = levels
        .iter()
        .map(|(catalog, &access)| CatalogGrant {
            catalog: catalog.clone(),
            access: Some(access),
        })
        .collect();
    // The key's own level is its highest catalog level (Decision 1);
    // `requested_levels` refused an empty list, so the fallback never shows.
    let access = levels.values().copied().max().unwrap_or(Access::Read);
    let new = NewKey {
        name: &body.name,
        access,
        maintenance_report: false,
        grants: Grants::Catalogs(&names),
        default_catalog,
        actor,
        user: user.name,
        self_issued: true,
        expires_at,
        levels: &grants,
    };
    let created = key_rows::create_self_issued(
        app.accounts().executor(),
        &new,
        policy.max_keys_per_user,
        &audit,
        now,
    )
    .await?;
    split_event!(
        info,
        { key = %created.id, },
        { user = %user.name, },
        "self-issued key created"
    );
    let key = own(&app, user, KeyKind::Key, &created.id).await?;
    Ok(Json(CreatedKeyView {
        key: key.into(),
        secret: created.key,
    }))
}

/// `PATCH /me/keys/{id}`: renames one of the user's live keys.
///
/// # Errors
/// 403 for a bearer caller; 404 for another user's key or an unknown id;
/// 409 for a bad or taken name or a revoked key; 422 without `name`.
#[tracing::instrument(level = "debug", skip_all)]
async fn rename_key(
    State(app): State<Arc<App>>,
    Extension(principal): Extension<Arc<Principal>>,
    Path(id): Path<String>,
    Json(body): Json<RenameBody>,
) -> Result<Json<KeyView>, AppError> {
    let user = session_user(&principal)?;
    let target = own(&app, user, KeyKind::Key, &id).await?;
    key_rows::rename_by_id(app.accounts().executor(), &target.id, &body.name).await?;
    Ok(Json(
        own(&app, user, KeyKind::Key, &target.id).await?.into(),
    ))
}

/// `DELETE /me/keys/{id}`: revokes one of the user's keys; it
/// authenticates nothing from the next request on.
///
/// # Returns
/// The key as it now is.
///
/// # Errors
/// 403 for a bearer caller; 404 for another user's key or an unknown id;
/// 409 if it is already revoked.
#[tracing::instrument(level = "debug", skip_all)]
async fn revoke_key(
    State(app): State<Arc<App>>,
    audit: crate::store::audit::AuditActor,
    Extension(principal): Extension<Arc<Principal>>,
    Path(id): Path<String>,
) -> Result<Json<KeyView>, AppError> {
    revoke_own(&app, &principal, KeyKind::Key, &id, &audit).await
}

/// `GET /me/grants?after=&limit=`: one page of the user's OAuth grants, with
/// `next` while more follow (issue #1081).
///
/// # Errors
/// As [`list_keys`].
#[tracing::instrument(level = "debug", skip_all)]
async fn list_grants(
    State(app): State<Arc<App>>,
    Extension(principal): Extension<Arc<Principal>>,
    Query(query): Query<CredentialPageQuery>,
) -> Result<Json<OwnGrants>, AppError> {
    let user = session_user(&principal)?;
    let Paged {
        items: grants,
        next,
    } = owned(&app, user, KeyKind::OAuth, &query).await?;
    let ceiling = credentials_ceiling(&app, user, &grants).await?;
    Ok(Json(OwnGrants {
        grants,
        ceiling,
        next,
    }))
}

/// `DELETE /me/grants/{id}`: revokes one of the user's grants, and with it
/// every token issued under it.
///
/// # Errors
/// As [`revoke_key`].
#[tracing::instrument(level = "debug", skip_all)]
async fn revoke_grant(
    State(app): State<Arc<App>>,
    audit: crate::store::audit::AuditActor,
    Extension(principal): Extension<Arc<Principal>>,
    Path(id): Path<String>,
) -> Result<Json<KeyView>, AppError> {
    revoke_own(&app, &principal, KeyKind::OAuth, &id, &audit).await
}

/// `GET /me/consents`: the clients the user let back in without the consent
/// page (issue #1521), most recently used first.
///
/// # Errors
/// 403 for a bearer caller; 500 for a database failure.
#[tracing::instrument(level = "debug", skip_all)]
async fn list_consents(
    State(app): State<Arc<App>>,
    Extension(principal): Extension<Arc<Principal>>,
) -> Result<Json<OwnConsents>, AppError> {
    let user = session_user(&principal)?;
    let consents = consents::list(app.accounts().executor(), user.id).await?;
    Ok(Json(OwnConsents {
        consents: consents.into_iter().map(ConsentView::from).collect(),
    }))
}

/// `DELETE /me/consents/{id}`: forgets a remembered client: revokes every
/// live grant the user holds for it (its tokens stop working) and deletes
/// the consent, so its next authorization shows the page.
///
/// # Returns
/// `{grants}`: how many grants were revoked.
///
/// # Errors
/// 403 for a bearer caller; 404 for an unknown id, another user's consent or
/// one already forgotten (worded alike).
#[tracing::instrument(level = "debug", skip_all)]
async fn forget_consent(
    State(app): State<Arc<App>>,
    audit: crate::store::audit::AuditActor,
    Extension(principal): Extension<Arc<Principal>>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    let user = session_user(&principal)?;
    let grants = consents::forget(
        app.accounts().executor(),
        user.id,
        &id,
        &audit,
        app.clock().now(),
    )
    .await?
    .ok_or_else(|| OkfError::NotFound {
        path: format!("me/consents/{id}"),
    })?;
    Ok(Json(serde_json::json!({ "grants": grants })))
}

/// `PUT /me/grants/{id}/catalogs`: sets the catalogs and levels of one of the
/// user's own OAuth grants. The grant's existing tokens see the change on
/// their next request, with no new sign-in.
///
/// A self-issued grant (made by consent) may gain and lose catalogs and
/// change levels, within the user's ceiling, read in the edit's own
/// transaction. A grant from an admin-minted sign-in code may only be
/// narrowed. Asking for what the grant already has changes nothing.
///
/// # Returns
/// The grant as it now is.
///
/// # Errors
/// 403 for a bearer caller; 404 for another user's grant, a key or an
/// unknown id (worded alike); 400 for no catalogs, a repeated catalog or an
/// unknown level; 409 for a revoked or all-catalogs grant, an `admin` level,
/// or widening a grant that came from an admin-minted code (the message
/// names why); 422 above the user's ceiling (`limit: "ceiling"`) or for an
/// unknown body field.
#[tracing::instrument(level = "debug", skip_all)]
async fn set_grant_catalogs(
    State(app): State<Arc<App>>,
    audit: crate::store::audit::AuditActor,
    Extension(principal): Extension<Arc<Principal>>,
    Path(id): Path<String>,
    Json(body): Json<SetGrantCatalogsBody>,
) -> Result<Json<KeyView>, AppError> {
    let user = session_user(&principal)?;
    let levels = requested_levels(&body.catalogs)?;
    // The store checks the owner under the grant's lock and answers 404
    // for anyone else's grant, so this is the only ownership check.
    let changed = grant_edit::set_own_catalogs(
        app.accounts().executor(),
        &id,
        user.id,
        &levels,
        &audit,
        app.clock().now(),
    )
    .await?;
    if changed {
        split_event!(
            info,
            { credential = %id, },
            { user = %user.name, },
            "self-service grant catalogs changed"
        );
    }
    Ok(Json(own(&app, user, KeyKind::OAuth, &id).await?.into()))
}

/// The body of [`revoke_key`] and [`revoke_grant`]: revokes the session
/// user's own credential and reloads the key cache, so it stops working at
/// once.
///
/// # Arguments
/// * `app` - the application.
/// * `principal` - the caller.
/// * `kind` - an API key or an OAuth grant.
/// * `id` - the credential's id.
///
/// # Returns
/// The credential as it now is.
///
/// # Errors
/// 403 for a bearer caller; 404 for another user's credential or an
/// unknown id; 409 if it is already revoked.
#[tracing::instrument(level = "debug", skip_all)]
async fn revoke_own(
    app: &App,
    principal: &Principal,
    kind: KeyKind,
    id: &str,
    audit: &crate::store::audit::AuditActor,
) -> Result<Json<KeyView>, AppError> {
    let user = session_user(principal)?;
    let target = own(app, user, kind, id).await?;
    key_rows::revoke_by_id(
        app.accounts().executor(),
        &target.id,
        audit,
        app.clock().now(),
    )
    .await?;
    split_event!(
        info,
        { credential = %target.id, },
        { user = %user.name, },
        "self-service revoke"
    );
    Ok(Json(own(app, user, kind, &target.id).await?.into()))
}

/// `PUT /me/password`: sets or changes the user's password. The current
/// password is required when one is set. The change, the end of the
/// user's other sessions (unless `keep_sessions`) and the notice mail are
/// one transaction, which also refuses a session that ended, or a
/// password that changed, after the current password was checked.
///
/// # Returns
/// 204.
///
/// # Errors
/// 403 for a bearer caller, a wrong current password, a locked account or
/// a password that changed meanwhile (never 401 for these, which the
/// console reads as "signed out"); 401 once this session has ended; 422
/// for a password the policy refuses (`limit: "password"`) or a body
/// without `new_password`.
#[tracing::instrument(level = "debug", skip_all)]
async fn change_password(
    State(app): State<Arc<App>>,
    Extension(principal): Extension<Arc<Principal>>,
    session: Option<Extension<ConsoleSession>>,
    Json(body): Json<PasswordBody>,
) -> Result<StatusCode, AppError> {
    let (user, session) = session_and_user(&principal, session)?;
    // The cheap policy check first, so a refused password costs no argon2
    // check and counts no failure.
    passwords::check_policy(&body.new_password)?;
    let now = app.clock().now();
    let record = users::find(app.accounts().executor(), user.name).await?;
    let replaces = if record.has_password {
        let current = body.current_password.as_deref().unwrap_or_default();
        match passwords::verify_user(app.accounts().executor(), user.id, current, now).await? {
            SignInOutcome::Ok(verified) => Some(verified.stamp),
            SignInOutcome::Failed => {
                return Err(OkfError::Forbidden {
                    reason: "the current password is incorrect".to_string(),
                }
                .into())
            }
            SignInOutcome::Locked => {
                return Err(OkfError::Forbidden {
                    reason: "too many wrong passwords; try again in a few minutes".to_string(),
                }
                .into())
            }
        }
    } else {
        None
    };
    // Hashed before the transaction opens, never while it holds the lock.
    let password = NewPassword::hash(&body.new_password).await?;
    // For the notice's address, from the database: the user cache can be a
    // `credential_ttl` behind an email change, and the notice must reach the
    // address the account has now.
    let account = users::find_auth(app.accounts().executor(), user.id)
        .await?
        .ok_or_else(|| OkfError::Unauthenticated {
            reason: "this session's user no longer exists".to_string(),
        })?;
    let change = SessionChange {
        user_id: user.id,
        session_id: &session.id,
        replaces: replaces.as_ref(),
        password: &password,
        keep_sessions: body.keep_sessions,
        now,
    };
    let ended = store_password_change(&app, &change, &account).await?;
    split_event!(
        info,
        { ended, },
        { user = %user.name, },
        "password changed from the account page"
    );
    Ok(StatusCode::NO_CONTENT)
}

/// Stores a password change, ends the other sessions unless kept and
/// queues the notice, in one transaction; nothing runs after its commit
/// but building the response.
///
/// # Arguments
/// * `app` - the application.
/// * `change` - the change.
/// * `account` - the user, for the notice's address.
///
/// # Returns
/// How many other sessions ended.
///
/// # Errors
/// As [`passwords::change_from_session_in`]; [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all)]
async fn store_password_change(
    app: &App,
    change: &SessionChange<'_>,
    account: &users::UserAuth,
) -> Result<u64, OkfError> {
    let mut tx = app.accounts().executor().begin().await?;
    let ended = passwords::change_from_session_in(&mut tx, change).await?;
    notify_method_added(app, &mut tx, account, "a new password").await?;
    tx.commit().await?;
    Ok(ended)
}

/// What `DELETE /me`'s re-authentication proved, owned until the deletion
/// borrows it as a [`users::Proof`].
enum Proved {
    /// The stored hash the typed password matched.
    Password(passwords::PasswordStamp),
    /// The raw credential id of the passkey that answered.
    Passkey(Vec<u8>),
    /// The provider and subject of the linked identity that re-authenticated.
    Oidc { provider: String, subject: String },
}

/// `DELETE /me`: deletes the signed-in person's own account (issue #355),
/// after they re-authenticate in the same request: the current password
/// (`{"password"}`, checked with the sign-in lockout), or an assertion
/// from one of their passkeys (`{"passkey"}`, answering
/// `POST /me/passkeys/confirm/start`), or the provider re-authentication
/// that `POST /me/identities/{provider}/reauth` and the provider's callback
/// finished for this session (`{"oidc_reauth": true}`, single use, valid for
/// [`crate::oidc::REAUTH_PROOF_TTL`]; its ID token must carry an `auth_time`
/// within [`crate::oidc::REAUTH_AUTH_TIME_WINDOW`]). The deletion is `users::delete_own`:
/// keys, grants, sign-in codes, sessions, passkeys, linked identities,
/// entitlements, memberships and the personal team go in one transaction
/// under the user's row lock, recorded as `user.deleted` with the person
/// as the actor. It is refused, with the reason, while the personal team
/// owns a catalog, while the user is a shared team's last owner, and for
/// the last admin user; the account is never disabled instead.
///
/// # Returns
/// 204, clearing the session and passkey ceremony cookies, whichever
/// proof was used.
///
/// # Errors
/// 400 for a body with none or more than one proof; 403 for a bearer
/// caller, a wrong password, a locked account, a passkey that does not
/// verify, another session's ceremony, or a password, passkey or linked
/// identity changed meanwhile (never 401, which the console reads as
/// "signed out"); 401 once this session has ended; 404 for a passkey while
/// passkeys are off, or a re-authentication while OIDC is off; 409 for a
/// refusal of the deletion rules; 410 for an expired passkey ceremony, or a
/// provider re-authentication that was never finished, expired or was used.
#[tracing::instrument(level = "debug", skip_all)]
async fn delete_account(
    State(app): State<Arc<App>>,
    Extension(principal): Extension<Arc<Principal>>,
    session: Option<Extension<ConsoleSession>>,
    actor: AuditActor,
    headers: HeaderMap,
    Json(body): Json<DeleteAccountBody>,
) -> Result<Response, AppError> {
    let (user, session) = session_and_user(&principal, session)?;
    let now = app.clock().now();
    // Both cookies go on every successful deletion: the session, and any
    // passkey ceremony this browser started, whichever proof was used.
    let mut answer = clear_cookie(&app);
    append_all(&mut answer, &passkeys_http::clear_ceremony_cookie(&app));
    // Each arm proves it is the person; what it proved is checked again
    // under the user's row lock by `delete_own`.
    let proved = match (body.password, body.passkey, body.oidc_reauth) {
        (Some(password), None, None) => {
            match passwords::verify_user(app.accounts().executor(), user.id, &password, now).await?
            {
                SignInOutcome::Ok(verified) => Proved::Password(verified.stamp),
                SignInOutcome::Failed => {
                    return Err(OkfError::Forbidden {
                        reason: "the password is incorrect".to_string(),
                    }
                    .into())
                }
                SignInOutcome::Locked => {
                    return Err(OkfError::Forbidden {
                        reason: "too many wrong passwords; try again in a few minutes".to_string(),
                    }
                    .into())
                }
            }
        }
        (None, Some(assertion), None) => {
            let credential_id =
                passkeys_http::confirm(&app, &headers, &session, user.id, &assertion).await?;
            Proved::Passkey(credential_id)
        }
        (None, None, Some(true)) => {
            let proof = oidc_http::take_reauth(&app, &session, user.id).await?;
            Proved::Oidc {
                provider: proof.provider,
                subject: proof.subject,
            }
        }
        _ => {
            return Err(OkfError::InvalidPath {
                path: "body".to_string(),
                reason: "confirm with exactly one of your password, a passkey or a provider \
                         re-authentication"
                    .to_string(),
            }
            .into())
        }
    };
    let proof = match &proved {
        Proved::Password(stamp) => users::Proof::Password(stamp),
        Proved::Passkey(credential_id) => users::Proof::Passkey(credential_id),
        Proved::Oidc { provider, subject } => users::Proof::Oidc { provider, subject },
    };
    let own = users::OwnDeletion {
        user_id: user.id,
        name: user.name,
        session_id: &session.id,
        proof,
    };
    let deleted = users::delete_own_on(app.accounts().executor(), &own, &actor, now).await?;
    split_event!(
        info,
        { keys = deleted.keys, codes = deleted.codes, },
        { user = %user.name, },
        "account deleted from the account page"
    );
    Ok((StatusCode::NO_CONTENT, answer).into_response())
}

/// `GET /me/passkeys`: the user's passkeys.
///
/// # Errors
/// 403 for a bearer caller; 500 for a database failure.
#[tracing::instrument(level = "debug", skip_all)]
async fn list_passkeys(
    State(app): State<Arc<App>>,
    Extension(principal): Extension<Arc<Principal>>,
) -> Result<Json<PasskeyList>, AppError> {
    let user = session_user(&principal)?;
    let passkeys = passkeys::list(app.accounts().executor(), user.id)
        .await?
        .into_iter()
        .map(PasskeyView::from)
        .collect();
    Ok(Json(PasskeyList { passkeys }))
}

/// `PATCH /me/passkeys/{id}`: renames one of the user's passkeys.
///
/// # Returns
/// 204.
///
/// # Errors
/// 403 for a bearer caller; 404 for an unknown id or another user's
/// passkey; 422 for a name that is empty, over 64 characters or holds a
/// control character (`limit: "passkey_name"`).
#[tracing::instrument(level = "debug", skip_all)]
async fn rename_passkey(
    State(app): State<Arc<App>>,
    Extension(principal): Extension<Arc<Principal>>,
    Path(id): Path<String>,
    Json(body): Json<RenameBody>,
) -> Result<StatusCode, AppError> {
    let user = session_user(&principal)?;
    let name = passkey_name(&body.name)?;
    passkeys::rename(app.accounts().executor(), user.id, &id, &name).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `DELETE /me/passkeys/{id}`: removes one of the user's passkeys. The
/// last-method check runs under the user's row lock, so two removals at
/// once cannot both pass it.
///
/// # Returns
/// 204.
///
/// # Errors
/// 403 for a bearer caller; 404 for an unknown id or another user's
/// passkey; 409 when it is the user's last sign-in method.
#[tracing::instrument(level = "debug", skip_all)]
async fn remove_passkey(
    State(app): State<Arc<App>>,
    Extension(principal): Extension<Arc<Principal>>,
    Path(id): Path<String>,
) -> Result<StatusCode, AppError> {
    let user = session_user(&principal)?;
    passkeys::remove(app.accounts().executor(), user.id, &id).await?;
    split_event!(
        info,
        {},
        { user = %user.name, },
        "passkey removed from the account page"
    );
    Ok(StatusCode::NO_CONTENT)
}

/// `GET /me/identities`: the user's linked OIDC identities, and the
/// configured providers.
///
/// # Errors
/// 403 for a bearer caller; 500 for a database failure.
#[tracing::instrument(level = "debug", skip_all)]
async fn list_identities(
    State(app): State<Arc<App>>,
    Extension(principal): Extension<Arc<Principal>>,
) -> Result<Json<IdentityList>, AppError> {
    let user = session_user(&principal)?;
    let identities = identities::list(app.accounts().executor(), user.id)
        .await?
        .into_iter()
        .map(IdentityView::from)
        .collect();
    // `oidc()` is `None` without providers; `labels()` lists them by id.
    let providers = app.oidc().map_or_else(Vec::new, |oidc| {
        oidc.labels()
            .map(|(id, label)| ProviderView {
                id: id.to_string(),
                label: label.to_string(),
            })
            .collect()
    });
    Ok(Json(IdentityList {
        identities,
        providers,
    }))
}

/// `DELETE /me/identities/{provider}`: unlinks the user's identity at that
/// provider. The last-method check runs under the user's row lock.
///
/// # Returns
/// 204.
///
/// # Errors
/// 403 for a bearer caller; 404 when none is linked there (another
/// user's included); 409 when it is the user's last sign-in method.
#[tracing::instrument(level = "debug", skip_all)]
async fn unlink_identity(
    State(app): State<Arc<App>>,
    Extension(principal): Extension<Arc<Principal>>,
    Path(provider): Path<String>,
) -> Result<StatusCode, AppError> {
    let user = session_user(&principal)?;
    identities::unlink(app.accounts().executor(), user.id, &provider).await?;
    split_event!(
        info,
        { %provider, },
        { user = %user.name, },
        "identity unlinked from the account page"
    );
    Ok(StatusCode::NO_CONTENT)
}

/// `GET /me/sessions`: the user's console sessions, the current one marked.
///
/// # Errors
/// 403 for a bearer caller; 500 for a database failure.
#[tracing::instrument(level = "debug", skip_all)]
async fn list_sessions(
    State(app): State<Arc<App>>,
    Extension(principal): Extension<Arc<Principal>>,
    session: Option<Extension<ConsoleSession>>,
) -> Result<Json<SessionList>, AppError> {
    let (user, session) = session_and_user(&principal, session)?;
    let sessions = user_sessions::list(app.accounts().executor(), user.id, Some(&session.id))
        .await?
        .into_iter()
        .map(SessionView::from)
        .collect();
    Ok(Json(SessionList { sessions }))
}

/// `DELETE /me/sessions/{id_prefix}`: ends one of the user's sessions (the
/// current one too, which signs this browser out).
///
/// # Returns
/// 204.
///
/// # Errors
/// 403 for a bearer caller; 404 for a malformed prefix or one that matches
/// none of the user's sessions (another user's included); 409 for a prefix
/// that matches several.
#[tracing::instrument(level = "debug", skip_all)]
async fn revoke_session(
    State(app): State<Arc<App>>,
    Extension(principal): Extension<Arc<Principal>>,
    Path(id_prefix): Path<String>,
) -> Result<StatusCode, AppError> {
    let user = session_user(&principal)?;
    user_sessions::revoke_by_prefix(app.accounts().executor(), user.id, &id_prefix).await?;
    split_event!(
        info,
        { %id_prefix, },
        { user = %user.name, },
        "session ended from the account page"
    );
    Ok(StatusCode::NO_CONTENT)
}

/// `GET /me/sign-ins`: the user's recent sign-in attempts, newest first.
///
/// # Errors
/// 403 for a bearer caller; 500 for a database failure.
#[tracing::instrument(level = "debug", skip_all)]
async fn list_sign_ins(
    State(app): State<Arc<App>>,
    Extension(principal): Extension<Arc<Principal>>,
) -> Result<Json<SignInList>, AppError> {
    let user = session_user(&principal)?;
    let sign_ins = sign_in_events::recent(app.accounts().executor(), user.name, RECENT_SIGN_INS)
        .await?
        .into_iter()
        .map(SignInView::from)
        .collect();
    Ok(Json(SignInList { sign_ins }))
}

#[cfg(test)]
mod tests {
    use chrono::{DateTime, TimeDelta, Utc};
    use serde_json::json;

    use std::sync::Arc;
    use std::time::Duration;

    use axum::http::StatusCode;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use base64::Engine as _;
    use tokio::time::timeout;

    use super::{key_expiry, requested_levels, within_ceiling, CatalogLevelBody, PasswordBody};
    use crate::db::{TEST_TEAM, TEST_USER};
    use crate::error::OkfError;
    use crate::http::api::testing::{
        allow, app, fail_on, keys, send, wait_for_lock_waiters, Browser, Payload, Reply,
    };
    use crate::http::console_session::COOKIE;
    use crate::http::passkeys::CEREMONY_COOKIE;
    use crate::mail::queue as mail_queue;
    use crate::mcp::testing::TestApp;
    use crate::store::audit::AuditActor;
    use crate::store::ceiling::NewEntitlement;
    use crate::store::ceiling::{self, Ceiling};
    use crate::store::keys::{insert_legacy_test_key, Access, Grants};
    use crate::store::oauth::clients::ClientKind;
    use crate::store::oauth::codes::{self as code_rows, insert_test_client, NewSignInCode};
    use crate::store::passkeys::{self, testing::passkey_for};
    use crate::store::settings::{self, SettingKey};
    use crate::store::sign_in_events::{self, Method, Outcome};
    use crate::store::users::AdminChange;
    use crate::store::users::{self, NewUser};
    use crate::store::{identities, passwords};

    /// Creates user `name` with these entitlements, applies the change messages, and signs it in.
    async fn member(test: &TestApp, name: &str, grants: &[(&str, Access)]) -> Browser {
        let pool = test.app.accounts().executor();
        users::create(
            pool,
            &NewUser {
                name,
                display_name: &crate::labels::DisplayName::default(),
            },
            &AuditActor::cli(),
            Utc::now(),
        )
        .await
        .expect("create the user");
        crate::invalidate::testing::applied(&test.app, async {
            for (catalog, access) in grants {
                ceiling::entitle(
                    pool,
                    &NewEntitlement {
                        user: name,
                        catalog,
                        access: *access,
                    },
                    &AuditActor::cli(),
                    Utc::now(),
                )
                .await
                .expect("entitle");
            }
        })
        .await;
        Browser::session_for(test, name).await
    }

    /// How long a race test waits for another task or a lock.
    const BOUND: Duration = Duration::from_secs(30);

    /// The `users.id` of `name`.
    async fn user_id(test: &TestApp, name: &str) -> String {
        sqlx::query_scalar("SELECT id FROM users WHERE name = $1")
            .bind(name)
            .fetch_one(test.app.accounts().executor())
            .await
            .expect("the user's id")
    }

    /// Gives `user_id` a software passkey called `name`.
    ///
    /// # Returns
    /// Its API id (unpadded base64url).
    async fn add_passkey(test: &TestApp, user_id: &str, name: &str) -> String {
        let passkey = passkey_for(user_id);
        passkeys::add(
            test.app.accounts().executor(),
            user_id,
            &passkey,
            name,
            Utc::now(),
        )
        .await
        .expect("add the passkey");
        URL_SAFE_NO_PAD.encode(passkey.cred_id().as_slice())
    }

    /// How many passkeys and identities `user_id` has.
    async fn methods_of(test: &TestApp, user_id: &str) -> (i64, i64) {
        sqlx::query_as(
            "SELECT (SELECT count(*) FROM user_passkeys WHERE user_id = $1), \
                    (SELECT count(*) FROM user_identities WHERE user_id = $1)",
        )
        .bind(user_id)
        .fetch_one(test.app.accounts().executor())
        .await
        .expect("count the methods")
    }

    /// The stored password hash of `user_id`.
    async fn hash_of(test: &TestApp, user_id: &str) -> Option<String> {
        sqlx::query_scalar("SELECT password_hash FROM users WHERE id = $1")
            .bind(user_id)
            .fetch_one(test.app.accounts().executor())
            .await
            .expect("read the hash")
    }

    /// `PUT /api/v1/me/password` with this body.
    async fn put_password(test: &TestApp, browser: &mut Browser, body: serde_json::Value) -> Reply {
        browser
            .send(test, "PUT", "/api/v1/me/password", Payload::Json(body))
            .await
    }

    /// A create body for one catalog at one level.
    fn one(name: &str, catalog: &str, access: &str) -> serde_json::Value {
        json!({"name": name, "catalogs": [{"catalog": catalog, "access": access}]})
    }

    #[tokio::test]
    async fn every_self_service_route_refuses_a_bearer_key() {
        let test = app().await;
        let keys = keys(&test).await;
        let rows: [(&str, &str, Option<serde_json::Value>); 9] = [
            ("GET", "/api/v1/me/keys", None),
            ("POST", "/api/v1/me/keys", Some(one("k", "main", "read"))),
            ("PATCH", "/api/v1/me/keys/x", Some(json!({"name": "y"}))),
            ("DELETE", "/api/v1/me/keys/x", None),
            ("GET", "/api/v1/me/grants", None),
            ("DELETE", "/api/v1/me/grants/x", None),
            ("GET", "/api/v1/me/consents", None),
            ("DELETE", "/api/v1/me/consents/x", None),
            (
                "PUT",
                "/api/v1/me/grants/x/catalogs",
                Some(json!({"catalogs": [{"catalog": "main", "access": "read"}]})),
            ),
        ];
        for (method, uri, body) in rows {
            let (status, answer) = send(&test, method, uri, Some(&keys.admin), body).await;
            assert_eq!(status.as_u16(), 403, "{method} {uri}: {answer}");
        }
    }

    #[tokio::test]
    async fn a_key_may_read_its_users_account_and_an_unassigned_key_gets_404() {
        let test = app().await;
        let legacy = insert_legacy_test_key(
            test.app.accounts().executor(),
            "legacy",
            Access::Read,
            "legacy",
            Utc::now(),
        )
        .await;
        let keys = keys(&test).await;

        let (status, me) = send(&test, "GET", "/api/v1/me", Some(&keys.read), None).await;
        let (unassigned, _) = send(&test, "GET", "/api/v1/me", Some(&legacy), None).await;

        assert_eq!(status.as_u16(), 200, "{me}");
        assert_eq!(me["user"], TEST_USER);
        assert_eq!(me["user_id"], user_id(&test, TEST_USER).await);
        assert_eq!(me["session"], false);
        assert_eq!(me["teams"], json!([TEST_TEAM]));
        assert_eq!(unassigned.as_u16(), 404);
    }

    #[tokio::test]
    async fn a_recreated_name_has_a_new_subject_and_old_principal_cannot_read_it() {
        let test = app().await;
        let mut first = member(&test, "alice", &[]).await;
        let (_, original) = first
            .send(&test, "GET", "/api/v1/me", Payload::Empty)
            .await
            .parts();
        let old_id = original["user_id"]
            .as_str()
            .expect("original subject")
            .to_string();
        let mut stale = (*crate::mcp::testing::principal(&[], None)).clone();
        stale.user = Some("alice".to_string());
        stale.user_id = Some(old_id.clone());
        stale.kind = crate::auth::CredentialKind::Session {
            user_id: old_id.clone(),
        };
        let mut actor = AuditActor::cli();
        actor.user_id = Some(old_id.clone());

        users::delete_on(
            test.app.accounts().executor(),
            "alice",
            users::DeleteOptions::default(),
            &AuditActor::cli(),
            Utc::now(),
        )
        .await
        .expect("delete original");
        let mut replacement = member(&test, "alice", &[]).await;
        let (_, current) = replacement
            .send(&test, "GET", "/api/v1/me", Payload::Empty)
            .await
            .parts();
        assert_eq!(current["user"], original["user"]);
        assert_ne!(current["user_id"], old_id);
        assert_eq!(current["user_id"], user_id(&test, "alice").await);
        assert!(matches!(
            super::account_view(&test.app, &stale).await,
            Err(OkfError::NotFound { .. })
        ));
        let audit_before = crate::store::audit::testing::entries(
            test.app.accounts().executor(),
            "user.display_name_changed",
        )
        .await;
        let changed = super::update_account(
            axum::extract::State(test.app.clone()),
            actor,
            axum::Extension(Arc::new(stale)),
            axum::Json(super::DisplayNameBody {
                display_name: "wrong account".to_string(),
            }),
        )
        .await;
        assert!(changed.is_err(), "stale profile update must be refused");
        assert_eq!(
            users::find(test.app.accounts().executor(), "alice")
                .await
                .expect("replacement")
                .display_name,
            ""
        );
        let audit_after = crate::store::audit::testing::entries(
            test.app.accounts().executor(),
            "user.display_name_changed",
        )
        .await;
        assert_eq!(audit_after.len(), audit_before.len());
    }

    #[tokio::test]
    async fn a_session_creates_lists_renames_and_revokes_its_own_key() {
        let test = app().await;
        let mut alice = member(&test, "alice", &[("main", Access::Write)]).await;

        let (created, body) = alice
            .send(
                &test,
                "POST",
                "/api/v1/me/keys",
                Payload::Json(one("laptop", "main", "write")),
            )
            .await
            .parts();
        let secret = body["secret"]
            .as_str()
            .expect("the secret, once")
            .to_string();
        let id = body["key"]["id"].as_str().expect("an id").to_string();
        let (_, whoami) = send(&test, "GET", "/api/v1/whoami", Some(&secret), None).await;
        let (_, key_account) = send(&test, "GET", "/api/v1/me", Some(&secret), None).await;
        let (_, session_account) = alice
            .send(&test, "GET", "/api/v1/me", Payload::Empty)
            .await
            .parts();
        let expected_subject = user_id(&test, "alice").await;
        assert_eq!(key_account["user_id"], expected_subject);
        assert_eq!(session_account["user_id"], expected_subject);
        let (_, listed) = alice
            .send(&test, "GET", "/api/v1/me/keys", Payload::Empty)
            .await
            .parts();
        let (renamed, view) = alice
            .send(
                &test,
                "PATCH",
                &format!("/api/v1/me/keys/{id}"),
                Payload::Json(json!({"name": "desk"})),
            )
            .await
            .parts();
        let (revoked, gone) = alice
            .send(
                &test,
                "DELETE",
                &format!("/api/v1/me/keys/{id}"),
                Payload::Empty,
            )
            .await
            .parts();
        let (refused, _) = send(&test, "GET", "/api/v1/whoami", Some(&secret), None).await;
        let (rotated_status, rotated) = alice
            .send(
                &test,
                "POST",
                "/api/v1/me/keys",
                Payload::Json(one("replacement", "main", "write")),
            )
            .await
            .parts();
        assert_eq!(rotated_status.as_u16(), 200);
        let replacement_secret = rotated["secret"].as_str().expect("replacement key");
        let (replacement_status, replacement_account) =
            send(&test, "GET", "/api/v1/me", Some(replacement_secret), None).await;
        assert_eq!(replacement_status.as_u16(), 200);
        assert_eq!(replacement_account["user_id"], expected_subject);

        assert_eq!(created.as_u16(), 200, "{body}");
        assert_eq!(body["key"]["self_issued"], true);
        assert_eq!(body["key"]["access"], "write");
        assert_eq!(body["key"]["actor"], "laptop");
        assert_eq!(body["key"]["user"], "alice");
        assert_eq!(whoami["user"], "alice");
        assert_eq!(whoami["catalogs"], json!(["main"]));
        // Only alice's keys: the fixture user's are not listed.
        assert_eq!(listed["keys"].as_array().map(Vec::len), Some(1), "{listed}");
        // Issue #736: the ceiling on the live keys' catalogs only.
        assert_eq!(listed["ceiling"], json!({"main": "write"}));
        // The secret is shown once: no later answer holds it.
        for later in [&listed, &view, &gone] {
            assert!(!later.to_string().contains(&secret), "{later}");
        }
        assert_eq!(renamed.as_u16(), 200, "{view}");
        assert_eq!(view["name"], "desk");
        assert_eq!(revoked.as_u16(), 200);
        assert!(gone["revoked_at"].is_string());
        assert_eq!(refused.as_u16(), 401);
    }

    #[tokio::test]
    async fn another_users_key_is_a_404_for_a_session() {
        let test = app().await;
        let keys = keys(&test).await;
        let mut alice = member(&test, "alice", &[("main", Access::Read)]).await;
        let (_, listed) = send(&test, "GET", "/api/v1/keys", Some(&keys.admin), None).await;
        let reader = listed["keys"]
            .as_array()
            .expect("a list")
            .iter()
            .find(|key| key["name"] == "reader")
            .expect("the fixture read key")["id"]
            .as_str()
            .expect("an id")
            .to_string();

        let (renamed, _) = alice
            .send(
                &test,
                "PATCH",
                &format!("/api/v1/me/keys/{reader}"),
                Payload::Json(json!({"name": "mine"})),
            )
            .await
            .parts();
        let (revoked, _) = alice
            .send(
                &test,
                "DELETE",
                &format!("/api/v1/me/keys/{reader}"),
                Payload::Empty,
            )
            .await
            .parts();

        assert_eq!(renamed.as_u16(), 404);
        assert_eq!(revoked.as_u16(), 404);
    }

    #[tokio::test]
    async fn a_session_acts_on_its_own_key_by_id_but_not_another_users_or_a_grant() {
        let test = app().await;
        let mut alice = member(&test, "alice", &[("main", Access::Read)]).await;
        let mut bob = member(&test, "bob", &[("main", Access::Read)]).await;
        let (made, created) = alice
            .send(
                &test,
                "POST",
                "/api/v1/me/keys",
                Payload::Json(one("a", "main", "read")),
            )
            .await
            .parts();
        assert_eq!(made.as_u16(), 200, "{created}");
        let id = created["key"]["id"].as_str().expect("an id").to_string();

        let (renamed, _) = bob
            .send(
                &test,
                "PATCH",
                &format!("/api/v1/me/keys/{id}"),
                Payload::Json(json!({"name": "stolen"})),
            )
            .await
            .parts();
        let (as_grant, _) = alice
            .send(
                &test,
                "DELETE",
                &format!("/api/v1/me/grants/{id}"),
                Payload::Empty,
            )
            .await
            .parts();
        let (bobs, bobs_list) = bob
            .send(&test, "GET", "/api/v1/me/keys", Payload::Empty)
            .await
            .parts();
        let (own, own_renamed) = alice
            .send(
                &test,
                "PATCH",
                &format!("/api/v1/me/keys/{id}"),
                Payload::Json(json!({"name": "mine"})),
            )
            .await
            .parts();

        assert_eq!(renamed.as_u16(), 404);
        assert_eq!(as_grant.as_u16(), 404, "a key is not a grant");
        assert_eq!(bobs.as_u16(), 200);
        assert!(
            bobs_list["keys"].as_array().expect("a list").is_empty(),
            "{bobs_list}"
        );
        assert_eq!(own.as_u16(), 200, "{own_renamed}");
        assert_eq!(own_renamed["name"], "mine");
    }

    #[tokio::test]
    async fn a_key_above_the_ceiling_is_a_422_naming_the_limit() {
        let test = app().await;
        let mut alice = member(&test, "alice", &[("main", Access::Read)]).await;

        let (write, too_high) = alice
            .send(
                &test,
                "POST",
                "/api/v1/me/keys",
                Payload::Json(one("a", "main", "write")),
            )
            .await
            .parts();
        let (other, outside) = alice
            .send(
                &test,
                "POST",
                "/api/v1/me/keys",
                Payload::Json(one("b", "other", "read")),
            )
            .await
            .parts();
        let (admin, _) = alice
            .send(
                &test,
                "POST",
                "/api/v1/me/keys",
                Payload::Json(one("c", "main", "admin")),
            )
            .await
            .parts();
        let (all, _) = alice
            .send(
                &test,
                "POST",
                "/api/v1/me/keys",
                Payload::Json(json!({"name": "d", "all": true, "catalogs": []})),
            )
            .await
            .parts();
        let (none, _) = alice
            .send(
                &test,
                "POST",
                "/api/v1/me/keys",
                Payload::Json(json!({"name": "e", "catalogs": []})),
            )
            .await
            .parts();

        let mut for_bob = one("f", "main", "read");
        for_bob["user"] = json!("bob");
        let (other_user, _) = alice
            .send(&test, "POST", "/api/v1/me/keys", Payload::Json(for_bob))
            .await
            .parts();
        let mut reporter = one("g", "main", "read");
        reporter["maintenance_report"] = json!(true);
        let (reporting, _) = alice
            .send(&test, "POST", "/api/v1/me/keys", Payload::Json(reporter))
            .await
            .parts();
        let (_, listed) = alice
            .send(&test, "GET", "/api/v1/me/keys", Payload::Empty)
            .await
            .parts();

        assert_eq!(write.as_u16(), 422, "{too_high}");
        assert_eq!(too_high["error"], "LimitExceeded");
        assert_eq!(too_high["limit"], "ceiling");
        assert_eq!(other.as_u16(), 422, "{outside}");
        assert_eq!(outside["limit"], "ceiling");
        assert_eq!(admin.as_u16(), 422, "never an admin key");
        assert_eq!(all.as_u16(), 422, "no all-catalogs self-issued key");
        assert_eq!(none.as_u16(), 400, "a key names a catalog");
        assert_eq!(
            other_user.as_u16(),
            422,
            "a key belongs to the signed-in user"
        );
        assert_eq!(reporting.as_u16(), 422, "never a maintenance reporter");
        assert_eq!(listed["keys"], json!([]), "nothing was created");
    }

    #[tokio::test]
    async fn the_key_limit_counts_live_self_issued_keys() {
        let test = app().await;
        let mut alice = member(&test, "alice", &[("main", Access::Read)]).await;
        crate::invalidate::testing::applied(&test.app, async {
            settings::set(
                test.app.accounts().executor(),
                SettingKey::MaxKeysPerUser,
                "1",
                &AuditActor::cli(),
                Utc::now(),
            )
            .await
            .expect("set the limit");
        })
        .await;

        let (first, body) = alice
            .send(
                &test,
                "POST",
                "/api/v1/me/keys",
                Payload::Json(one("a", "main", "read")),
            )
            .await
            .parts();
        let (second, refused) = alice
            .send(
                &test,
                "POST",
                "/api/v1/me/keys",
                Payload::Json(one("b", "main", "read")),
            )
            .await
            .parts();
        let id = body["key"]["id"].as_str().expect("an id").to_string();
        alice
            .send(
                &test,
                "DELETE",
                &format!("/api/v1/me/keys/{id}"),
                Payload::Empty,
            )
            .await
            .parts();
        let (third, _) = alice
            .send(
                &test,
                "POST",
                "/api/v1/me/keys",
                Payload::Json(one("c", "main", "read")),
            )
            .await
            .parts();
        crate::invalidate::testing::applied(&test.app, async {
            settings::set(
                test.app.accounts().executor(),
                SettingKey::MaxKeysPerUser,
                "2",
                &AuditActor::cli(),
                Utc::now(),
            )
            .await
            .expect("raise the limit");
        })
        .await;
        let (_, me) = alice
            .send(&test, "GET", "/api/v1/me", Payload::Empty)
            .await
            .parts();
        let (fourth, _) = alice
            .send(
                &test,
                "POST",
                "/api/v1/me/keys",
                Payload::Json(one("d", "main", "read")),
            )
            .await
            .parts();

        assert_eq!(first.as_u16(), 200, "{body}");
        assert_eq!(second.as_u16(), 422);
        assert_eq!(refused["error"], "LimitExceeded");
        assert_eq!(refused["limit"], "max_keys_per_user");
        assert_eq!(third.as_u16(), 200, "a revoked key frees its place");
        assert_eq!(me["limits"]["max_keys_per_user"], 2);
        assert_eq!(fourth.as_u16(), 200, "a raised limit applies at once");
    }

    #[tokio::test]
    async fn the_lifetime_limit_caps_and_defaults_the_expiry() {
        let test = app().await;
        let mut alice = member(&test, "alice", &[("main", Access::Read)]).await;
        crate::invalidate::testing::applied(&test.app, async {
            settings::set(
                test.app.accounts().executor(),
                SettingKey::MaxKeyLifetime,
                "24h",
                &AuditActor::cli(),
                Utc::now(),
            )
            .await
            .expect("set the lifetime");
        })
        .await;
        let later = |hours: i64| {
            (Utc::now() + TimeDelta::hours(hours))
                .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
        };

        let (defaulted, body) = alice
            .send(
                &test,
                "POST",
                "/api/v1/me/keys",
                Payload::Json(one("a", "main", "read")),
            )
            .await
            .parts();
        let mut long = one("b", "main", "read");
        long["expires_at"] = json!(later(48));
        let (too_long, refused) = alice
            .send(&test, "POST", "/api/v1/me/keys", Payload::Json(long))
            .await
            .parts();
        let mut short = one("c", "main", "read");
        short["expires_at"] = json!(later(2));
        let (within, kept) = alice
            .send(&test, "POST", "/api/v1/me/keys", Payload::Json(short))
            .await
            .parts();
        let mut past = one("d", "main", "read");
        past["expires_at"] = json!(later(-1));
        let (in_the_past, _) = alice
            .send(&test, "POST", "/api/v1/me/keys", Payload::Json(past))
            .await
            .parts();

        assert_eq!(defaulted.as_u16(), 200, "{body}");
        let expires: DateTime<Utc> = body["key"]["expires_at"]
            .as_str()
            .expect("an expiry")
            .parse()
            .expect("RFC 3339");
        let left = expires - Utc::now();
        assert!(
            left > TimeDelta::hours(23) && left <= TimeDelta::hours(24),
            "{left}"
        );
        assert_eq!(too_long.as_u16(), 422);
        assert_eq!(refused["limit"], "max_key_lifetime");
        assert_eq!(within.as_u16(), 200, "{kept}");
        assert_eq!(in_the_past.as_u16(), 400);
    }

    #[tokio::test]
    async fn an_admin_session_is_capped_for_its_own_keys() {
        let test = app().await;
        users::create(
            test.app.accounts().executor(),
            &NewUser {
                name: "alice",
                display_name: &crate::labels::DisplayName::default(),
            },
            &AuditActor::cli(),
            Utc::now(),
        )
        .await
        .expect("create alice");
        ceiling::entitle(
            test.app.accounts().executor(),
            &NewEntitlement {
                user: "alice",
                catalog: "main",
                access: Access::Read,
            },
            &AuditActor::cli(),
            Utc::now(),
        )
        .await
        .expect("entitle");
        crate::invalidate::testing::applied(&test.app, async {
            users::set_admin(
                test.app.accounts().executor(),
                "alice",
                AdminChange {
                    on: true,
                    allow_last: true,
                },
                &AuditActor::cli(),
                Utc::now(),
            )
            .await
            .expect("make alice admin");
        })
        .await;
        let mut alice = Browser::session_for(&test, "alice").await;

        let (admin_route, _) = alice
            .send(&test, "GET", "/api/v1/keys", Payload::Empty)
            .await
            .parts();
        let (capped, refused) = alice
            .send(
                &test,
                "POST",
                "/api/v1/me/keys",
                Payload::Json(one("a", "main", "write")),
            )
            .await
            .parts();

        assert_eq!(
            admin_route.as_u16(),
            200,
            "an admin session acts as an admin"
        );
        assert_eq!(capped.as_u16(), 422);
        assert_eq!(refused["limit"], "ceiling");
    }

    /// Remembers `client` for the user `name`: a consent on `main` at read,
    /// and one live grant of the user's for the client.
    ///
    /// # Returns
    /// The consent's id and the grant's id.
    async fn remember(test: &TestApp, name: &str, client: &str) -> (String, String) {
        let pool = test.app.accounts().executor();
        let user: String = sqlx::query_scalar("SELECT id FROM users WHERE name = $1")
            .bind(name)
            .fetch_one(pool)
            .await
            .expect("the user");
        let consent: String = sqlx::query_scalar(
            "INSERT INTO oauth_consents \
             (user_id, client_id, fingerprint, catalogs, created_at, last_used_at) \
             VALUES ($1, $2, $3, 1, now(), now()) RETURNING id",
        )
        .bind(&user)
        .bind(client)
        .bind(vec![7_u8; 32])
        .fetch_one(pool)
        .await
        .expect("insert the consent");
        sqlx::query(
            "INSERT INTO oauth_consent_catalogs (consent_id, catalog_id, access) \
             SELECT $1, id, 'read' FROM catalogs WHERE name = 'main'",
        )
        .bind(&consent)
        .execute(pool)
        .await
        .expect("insert the consent's catalog");
        let grant = crate::store::oauth::testing::insert_grant(
            pool,
            client,
            Access::Read,
            &["main"],
            Utc::now(),
        )
        .await;
        sqlx::query("UPDATE api_keys SET user_id = $2 WHERE id = $1")
            .bind(&grant)
            .bind(&user)
            .execute(pool)
            .await
            .expect("give the grant its user");
        (consent, grant)
    }

    #[tokio::test]
    async fn consents_list_and_forget_only_the_users_own() {
        let test = app().await;
        let mut alice = member(&test, "alice", &[("main", Access::Read)]).await;
        let _bob = member(&test, "bob", &[("main", Access::Read)]).await;
        let client = insert_test_client(
            test.app.accounts().executor(),
            "test-client",
            ClientKind::Dcr,
            "https://client.example.com/callback",
        )
        .await;
        let (alices, alices_grant) = remember(&test, "alice", &client.client_id).await;
        let (bobs, bobs_grant) = remember(&test, "bob", &client.client_id).await;

        let (_, listed) = alice
            .send(&test, "GET", "/api/v1/me/consents", Payload::Empty)
            .await
            .parts();
        let (foreign, _) = alice
            .send(
                &test,
                "DELETE",
                &format!("/api/v1/me/consents/{bobs}"),
                Payload::Empty,
            )
            .await
            .parts();
        let (unknown, _) = alice
            .send(
                &test,
                "DELETE",
                "/api/v1/me/consents/no-such-consent",
                Payload::Empty,
            )
            .await
            .parts();
        let csrf = alice.csrf.take();
        let (no_csrf, _) = alice
            .send(
                &test,
                "DELETE",
                &format!("/api/v1/me/consents/{alices}"),
                Payload::Empty,
            )
            .await
            .parts();
        alice.csrf = csrf;
        let still_live = test.app.find_grant(&alices_grant).await.unwrap().is_some();
        let (own, forgotten) = alice
            .send(
                &test,
                "DELETE",
                &format!("/api/v1/me/consents/{alices}"),
                Payload::Empty,
            )
            .await
            .parts();
        let (again, _) = alice
            .send(
                &test,
                "DELETE",
                &format!("/api/v1/me/consents/{alices}"),
                Payload::Empty,
            )
            .await
            .parts();
        let (_, after) = alice
            .send(&test, "GET", "/api/v1/me/consents", Payload::Empty)
            .await
            .parts();

        let listed = listed["consents"].as_array().expect("a list");
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0]["id"], alices.as_str());
        assert_eq!(listed[0]["catalogs"]["main"], "read");
        assert!(listed[0]["last_used_at"].is_string());
        assert_eq!(foreign.as_u16(), 404);
        assert_eq!(unknown.as_u16(), 404);
        assert_eq!(no_csrf.as_u16(), 403);
        assert!(still_live, "a refused request revokes nothing");
        assert_eq!(own.as_u16(), 200, "{forgotten}");
        assert_eq!(forgotten["grants"], 1);
        assert_eq!(again.as_u16(), 404);
        assert!(after["consents"].as_array().expect("a list").is_empty());
        assert!(test.app.find_grant(&alices_grant).await.unwrap().is_none());
        assert!(test.app.find_grant(&bobs_grant).await.unwrap().is_some());
    }

    #[tokio::test]
    async fn grants_list_and_revoke_only_the_users_own() {
        let test = app().await;
        let mut alice = member(&test, "alice", &[("main", Access::Read)]).await;
        let client = insert_test_client(
            test.app.accounts().executor(),
            "test-client",
            ClientKind::Dcr,
            "https://client.example.com/callback",
        )
        .await;
        let mut grants = Vec::new();
        crate::invalidate::testing::applied(&test.app, async {
            for (name, user) in [("phone", "alice"), ("tablet", TEST_USER)] {
                let catalogs = ["main".to_string()];
                let code = code_rows::create(
                    test.app.accounts().executor(),
                    &NewSignInCode {
                        name,
                        access: Access::Read,
                        grants: Grants::Catalogs(&catalogs),
                        default_catalog: None,
                        actor: name,
                        expires_at: Utc::now() + TimeDelta::hours(1),
                        user,
                    },
                    &crate::store::audit::AuditActor::cli(),
                    Utc::now(),
                )
                .await
                .expect("mint a code");
                grants.push(
                    code_rows::redeem(
                        test.app.accounts().executor(),
                        &code.id,
                        &client,
                        Utc::now(),
                    )
                    .await
                    .expect("redeem"),
                );
            }
        })
        .await;

        let (_, listed) = alice
            .send(&test, "GET", "/api/v1/me/grants", Payload::Empty)
            .await
            .parts();
        let (foreign, _) = alice
            .send(
                &test,
                "DELETE",
                &format!("/api/v1/me/grants/{}", grants[1]),
                Payload::Empty,
            )
            .await
            .parts();
        let (own, view) = alice
            .send(
                &test,
                "DELETE",
                &format!("/api/v1/me/grants/{}", grants[0]),
                Payload::Empty,
            )
            .await
            .parts();

        let names: Vec<&str> = listed["grants"]
            .as_array()
            .expect("a list")
            .iter()
            .filter_map(|grant| grant["id"].as_str())
            .collect();
        assert_eq!(names, [grants[0].as_str()]);
        assert_eq!(foreign.as_u16(), 404);
        assert_eq!(own.as_u16(), 200, "{view}");
        assert!(view["revoked_at"].is_string());
        assert!(test.app.find_grant(&grants[0]).await.unwrap().is_none());
        assert!(test.app.find_grant(&grants[1]).await.unwrap().is_some());
    }

    /// A live OAuth grant for `user` (`self_issued` as consent makes it, else
    /// as a redeemed admin code does) with these levels.
    async fn oauth_grant(
        test: &TestApp,
        user: &str,
        self_issued: bool,
        wanted: &[(&str, Access)],
    ) -> String {
        let pool = test.app.accounts().executor();
        let client = insert_test_client(
            pool,
            &format!("client-{user}-{self_issued}"),
            ClientKind::Dcr,
            "https://client.example.com/callback",
        )
        .await;
        let access = wanted
            .iter()
            .map(|(_, level)| *level)
            .max()
            .expect("a catalog");
        let id: String = sqlx::query_scalar(
            "INSERT INTO api_keys (name, access, all_catalogs, actor, created_at, kind, \
             client_id, user_id, self_issued) \
             SELECT 'laptop', $1, false, 'example-actor', now(), 'oauth', $2, u.id, $3 \
             FROM users u WHERE u.name = $4 RETURNING id",
        )
        .bind(access.as_str())
        .bind(&client.client_id)
        .bind(self_issued)
        .bind(user)
        .fetch_one(pool)
        .await
        .expect("insert the grant");
        for (catalog, level) in wanted {
            sqlx::query(
                "INSERT INTO key_catalogs (key_id, catalog_id, access) \
                 SELECT $1, id, $3 FROM catalogs WHERE name = $2",
            )
            .bind(&id)
            .bind(catalog)
            .bind((self_issued || *level != access).then(|| level.as_str()))
            .execute(pool)
            .await
            .expect("grant a catalog");
        }
        id
    }

    fn put_catalogs(entries: &[(&str, &str)]) -> Payload {
        Payload::Json(json!({"catalogs": entries.iter()
            .map(|(catalog, access)| json!({"catalog": catalog, "access": access}))
            .collect::<Vec<_>>()}))
    }

    #[tokio::test]
    async fn a_user_edits_their_own_grants_catalogs_and_the_next_request_sees_it() {
        let test = app().await;
        let mut alice = member(
            &test,
            "alice",
            &[("main", Access::Read), ("other", Access::Write)],
        )
        .await;
        let grant = oauth_grant(&test, "alice", true, &[("main", Access::Read)]).await;
        let uri = format!("/api/v1/me/grants/{grant}/catalogs");
        let before = test.app.find_grant(&grant).await.unwrap().expect("live");
        assert_eq!(before.level("other"), None);

        let (status, view) = crate::invalidate::testing::applied(&test.app, async {
            alice
                .send(
                    &test,
                    "PUT",
                    &uri,
                    put_catalogs(&[("main", "read"), ("other", "write")]),
                )
                .await
                .parts()
        })
        .await;

        assert_eq!(status.as_u16(), 200, "{view}");
        assert_eq!(view["kind"], "oauth");
        assert_eq!(
            view["catalog_access"],
            json!({"main": "read", "other": "write"})
        );
        let after = test.app.find_grant(&grant).await.unwrap().expect("live");
        assert_eq!(after.level("other"), Some(Access::Write));
        assert_eq!(after.level("main"), Some(Access::Read));

        let (shrunk, _) = crate::invalidate::testing::applied(&test.app, async {
            alice
                .send(&test, "PUT", &uri, put_catalogs(&[("other", "read")]))
                .await
                .parts()
        })
        .await;
        assert_eq!(shrunk.as_u16(), 200);
        let last = test.app.find_grant(&grant).await.unwrap().expect("live");
        assert_eq!(last.level("main"), None);
        assert_eq!(last.level("other"), Some(Access::Read));

        let audited = crate::store::audit::testing::entries(
            test.app.accounts().executor(),
            "key.catalogs_changed",
        )
        .await;
        assert_eq!(audited.len(), 2);
        assert_eq!(audited[0].actor_person.as_deref(), Some("alice"));
        assert_eq!(audited[0].target_kind, "grant");
    }

    #[tokio::test]
    async fn a_grant_edit_above_the_ceiling_is_a_422_and_a_widened_admin_code_a_409() {
        let test = app().await;
        let mut alice = member(&test, "alice", &[("main", Access::Read)]).await;
        let own = oauth_grant(&test, "alice", true, &[("main", Access::Read)]).await;
        let minted = oauth_grant(&test, "alice", false, &[("main", Access::Write)]).await;

        let (too_high, body) = alice
            .send(
                &test,
                "PUT",
                &format!("/api/v1/me/grants/{own}/catalogs"),
                put_catalogs(&[("main", "write")]),
            )
            .await
            .parts();
        let (outside, _) = alice
            .send(
                &test,
                "PUT",
                &format!("/api/v1/me/grants/{own}/catalogs"),
                put_catalogs(&[("main", "read"), ("other", "read")]),
            )
            .await
            .parts();
        let (widened, widened_body) = alice
            .send(
                &test,
                "PUT",
                &format!("/api/v1/me/grants/{minted}/catalogs"),
                put_catalogs(&[("main", "write"), ("other", "read")]),
            )
            .await
            .parts();
        let (narrowed, _) = crate::invalidate::testing::applied(&test.app, async {
            alice
                .send(
                    &test,
                    "PUT",
                    &format!("/api/v1/me/grants/{minted}/catalogs"),
                    put_catalogs(&[("main", "read")]),
                )
                .await
                .parts()
        })
        .await;
        let (bad_level, _) = alice
            .send(
                &test,
                "PUT",
                &format!("/api/v1/me/grants/{own}/catalogs"),
                put_catalogs(&[("main", "owner")]),
            )
            .await
            .parts();
        let (empty, _) = alice
            .send(
                &test,
                "PUT",
                &format!("/api/v1/me/grants/{own}/catalogs"),
                put_catalogs(&[]),
            )
            .await
            .parts();

        assert_eq!(too_high.as_u16(), 422, "{body}");
        assert_eq!(body["limit"], "ceiling");
        assert_eq!(outside.as_u16(), 422);
        assert_eq!(widened.as_u16(), 409, "{widened_body}");
        assert!(
            widened_body["message"]
                .as_str()
                .or(widened_body["reason"].as_str())
                .is_some_and(|reason| reason.contains("narrowed")),
            "{widened_body}"
        );
        assert_eq!(narrowed.as_u16(), 200);
        assert_eq!(bad_level.as_u16(), 400);
        assert_eq!(empty.as_u16(), 400);
        let still = test.app.find_grant(&own).await.unwrap().expect("live");
        assert_eq!(still.level("main"), Some(Access::Read));
    }

    #[tokio::test]
    async fn another_users_grant_and_an_unknown_one_get_the_same_404() {
        let test = app().await;
        let mut alice = member(&test, "alice", &[("main", Access::Read)]).await;
        let _bob = member(&test, "bob", &[("main", Access::Read)]).await;
        let bobs = oauth_grant(&test, "bob", true, &[("main", Access::Read)]).await;

        let (foreign, foreign_body) = alice
            .send(
                &test,
                "PUT",
                &format!("/api/v1/me/grants/{bobs}/catalogs"),
                put_catalogs(&[("main", "read")]),
            )
            .await
            .parts();
        let (unknown, unknown_body) = alice
            .send(
                &test,
                "PUT",
                "/api/v1/me/grants/no-such-grant/catalogs",
                put_catalogs(&[("main", "read")]),
            )
            .await
            .parts();

        assert_eq!(foreign.as_u16(), 404, "{foreign_body}");
        assert_eq!(unknown.as_u16(), 404);
        assert_eq!(
            foreign_body.to_string().replace(&bobs, "<id>"),
            unknown_body.to_string().replace("no-such-grant", "<id>"),
            "the answer does not reveal that the grant exists"
        );
    }

    #[tokio::test]
    async fn the_account_shows_teams_ceiling_and_password_state() {
        let test = app().await;
        let mut alice = member(
            &test,
            "alice",
            &[("main", Access::Read), ("other", Access::Write)],
        )
        .await;
        users::set_email(
            test.app.accounts().executor(),
            "alice",
            Some("alice@example.com"),
            &AuditActor::cli(),
            Utc::now(),
        )
        .await
        .expect("email");

        let (status, me) = alice
            .send(&test, "GET", "/api/v1/me", Payload::Empty)
            .await
            .parts();

        assert_eq!(status.as_u16(), 200, "{me}");
        assert_eq!(me["user"], "alice");
        assert_eq!(me["email"], "alice@example.com");
        assert_eq!(me["admin"], false);
        assert_eq!(me["has_password"], false);
        assert_eq!(me["session"], true);
        assert_eq!(me["password_sign_in"], true);
        assert_eq!(
            me["limits"],
            json!({"max_keys_per_user": 20, "max_key_lifetime_secs": null})
        );
        assert_eq!(me["teams"], json!(["alice"]));
        // Issue #736: the highest level only; the ceiling is paged.
        assert!(me.get("ceiling").is_none(), "{me}");
        assert_eq!(me["ceiling_access"], "write");
        let (status, page) = alice
            .send(&test, "GET", "/api/v1/me/ceiling", Payload::Empty)
            .await
            .parts();
        assert_eq!(status.as_u16(), 200, "{page}");
        assert_eq!(
            page["ceiling"],
            json!([
                {"catalog": "main", "access": "read"},
                {"catalog": "other", "access": "write"},
            ])
        );
        assert!(page.get("next").is_none(), "{page}");
    }

    /// Issue #736: `GET /me/ceiling` pages the ceiling in byte order with a
    /// cursor, filters it by a name prefix (lowercased, trimmed; one no
    /// name can start with finds nothing) and refuses a malformed cursor;
    /// `ceiling_access` is null for an empty ceiling.
    #[tokio::test]
    async fn the_ceiling_is_paged_and_found_by_prefix() {
        let test = app().await;
        let mut alice = member(
            &test,
            "alice",
            &[("main", Access::Read), ("other", Access::Write)],
        )
        .await;
        let (_, first) = alice
            .send(&test, "GET", "/api/v1/me/ceiling?limit=1", Payload::Empty)
            .await
            .parts();
        let next = first["next"].as_str().expect("a cursor").to_string();
        let (_, second) = alice
            .send(
                &test,
                "GET",
                &format!("/api/v1/me/ceiling?limit=1&after={next}"),
                Payload::Empty,
            )
            .await
            .parts();
        let (_, found) = alice
            .send(
                &test,
                "GET",
                "/api/v1/me/ceiling?prefix=%20OT",
                Payload::Empty,
            )
            .await
            .parts();
        let (_, nothing) = alice
            .send(
                &test,
                "GET",
                "/api/v1/me/ceiling?prefix=no%00pe",
                Payload::Empty,
            )
            .await
            .parts();
        let (bad_status, _) = alice
            .send(&test, "GET", "/api/v1/me/ceiling?after=%21", Payload::Empty)
            .await
            .parts();

        assert_eq!(
            first["ceiling"],
            json!([{"catalog": "main", "access": "read"}])
        );
        assert_eq!(
            second["ceiling"],
            json!([{"catalog": "other", "access": "write"}])
        );
        assert!(second.get("next").is_none(), "{second}");
        assert_eq!(
            found["ceiling"],
            json!([{"catalog": "other", "access": "write"}])
        );
        assert_eq!(nothing["ceiling"], json!([]));
        assert_eq!(bad_status.as_u16(), 400);

        let mut bob = member(&test, "bob", &[]).await;
        let (_, me) = bob
            .send(&test, "GET", "/api/v1/me", Payload::Empty)
            .await
            .parts();
        assert_eq!(me.get("ceiling_access"), Some(&serde_json::Value::Null));
    }

    #[test]
    fn requested_levels_refuse_an_empty_or_repeated_list() {
        let body = |entries: &[(&str, &str)]| -> Vec<CatalogLevelBody> {
            entries
                .iter()
                .map(|(catalog, access)| CatalogLevelBody {
                    catalog: catalog.to_string(),
                    access: access.to_string(),
                })
                .collect()
        };

        let empty = requested_levels(&body(&[]));
        let twice = requested_levels(&body(&[("main", "read"), ("main", "write")]));
        let bad = requested_levels(&body(&[("main", "owner")]));
        let good = requested_levels(&body(&[("main", "write"), ("other", "read")])).expect("valid");

        assert!(
            matches!(empty, Err(OkfError::InvalidPath { .. })),
            "{empty:?}"
        );
        assert!(
            matches!(twice, Err(OkfError::InvalidPath { .. })),
            "{twice:?}"
        );
        assert!(matches!(bad, Err(OkfError::InvalidPath { .. })), "{bad:?}");
        assert_eq!(good.get("main"), Some(&Access::Write));
        assert_eq!(good.get("other"), Some(&Access::Read));
    }

    #[test]
    fn within_ceiling_names_the_first_catalog_over_it() {
        let ceiling: Ceiling = [("main".to_string(), Access::Read)].into_iter().collect();
        let wanted = |catalog: &str, access| -> std::collections::BTreeMap<String, Access> {
            [(catalog.to_string(), access)].into_iter().collect()
        };

        assert!(within_ceiling(&wanted("main", Access::Read), &ceiling).is_ok());
        for refused in [
            wanted("main", Access::Write),
            wanted("main", Access::Admin),
            wanted("other", Access::Read),
        ] {
            let error = within_ceiling(&refused, &ceiling).expect_err("over the ceiling");
            assert!(
                matches!(
                    error,
                    OkfError::LimitExceeded {
                        limit: "ceiling",
                        ..
                    }
                ),
                "{error:?}"
            );
        }
    }

    #[test]
    fn key_expiry_defaults_to_and_is_capped_by_the_lifetime() {
        let now: DateTime<Utc> = "2026-11-12T12:00:00Z".parse().expect("time");
        let day = Some(std::time::Duration::from_secs(24 * 3600));

        assert_eq!(key_expiry(None, None, now).expect("none"), None);
        assert_eq!(
            key_expiry(None, day, now).expect("defaulted"),
            Some(now + TimeDelta::hours(24))
        );
        assert_eq!(
            key_expiry(Some("2026-11-12T18:00:00Z"), day, now).expect("within"),
            Some(now + TimeDelta::hours(6))
        );
        assert!(matches!(
            key_expiry(Some("2026-11-14T12:00:00Z"), day, now),
            Err(OkfError::LimitExceeded {
                limit: "max_key_lifetime",
                ..
            })
        ));
        assert!(matches!(
            key_expiry(Some("2026-11-12T11:00:00Z"), None, now),
            Err(OkfError::InvalidPath { .. })
        ));
        assert!(matches!(
            key_expiry(Some("tomorrow"), None, now),
            Err(OkfError::InvalidPath { .. })
        ));
        // An empty field is "no expiry asked for", as the console sends it.
        assert_eq!(key_expiry(Some(""), None, now).expect("empty"), None);
    }

    #[tokio::test]
    async fn every_account_route_refuses_a_bearer_key() {
        let test = app().await;
        let keys = keys(&test).await;
        let rows: [(&str, &str, Option<serde_json::Value>); 9] = [
            (
                "PUT",
                "/api/v1/me/password",
                Some(json!({"new_password": "a long new password"})),
            ),
            ("GET", "/api/v1/me/passkeys", None),
            ("PATCH", "/api/v1/me/passkeys/x", Some(json!({"name": "y"}))),
            ("DELETE", "/api/v1/me/passkeys/x", None),
            ("GET", "/api/v1/me/identities", None),
            ("DELETE", "/api/v1/me/identities/example", None),
            ("GET", "/api/v1/me/sessions", None),
            ("DELETE", "/api/v1/me/sessions/abcdef012345", None),
            ("GET", "/api/v1/me/sign-ins", None),
        ];
        for (method, uri, body) in rows {
            let (status, answer) = send(&test, method, uri, Some(&keys.admin), body).await;
            assert_eq!(status.as_u16(), 403, "{method} {uri}: {answer}");
        }
    }

    #[tokio::test]
    async fn changing_the_password_needs_the_current_one_and_revokes_other_sessions() {
        let test = app().await;
        let mut first = member(&test, "alice", &[]).await;
        let mut second = Browser::session_for(&test, "alice").await;
        let id = user_id(&test, "alice").await;
        users::set_email(
            test.app.accounts().executor(),
            "alice",
            Some("alice@example.com"),
            &AuditActor::cli(),
            Utc::now(),
        )
        .await
        .expect("email");
        passwords::set(
            test.app.accounts().executor(),
            &id,
            "correct horse battery",
            Utc::now(),
        )
        .await
        .expect("password");
        let change =
            |current: &str, new: &str| json!({"current_password": current, "new_password": new});

        let (missing, _) = put_password(
            &test,
            &mut first,
            json!({"new_password": "a long new password"}),
        )
        .await
        .parts();
        let (wrong, _) = put_password(
            &test,
            &mut first,
            change("not it at all", "a long new password"),
        )
        .await
        .parts();
        let (weak, refused) =
            put_password(&test, &mut first, change("correct horse battery", "short"))
                .await
                .parts();
        let unchanged = passwords::verify_user(
            test.app.accounts().executor(),
            &id,
            "correct horse battery",
            Utc::now(),
        )
        .await
        .expect("verify");
        let (changed, _) = put_password(
            &test,
            &mut first,
            change("correct horse battery", "a long new password"),
        )
        .await
        .parts();
        let (kept, _) = first
            .send(&test, "GET", "/api/v1/me", Payload::Empty)
            .await
            .parts();
        let (ended, _) = second
            .send(&test, "GET", "/api/v1/me", Payload::Empty)
            .await
            .parts();
        let queued = mail_queue::list(test.app.accounts().executor())
            .await
            .expect("the queue");
        let now_set = passwords::verify_user(
            test.app.accounts().executor(),
            &id,
            "a long new password",
            Utc::now(),
        )
        .await
        .expect("verify");

        assert_eq!(missing.as_u16(), 403, "a missing current password");
        assert_eq!(wrong.as_u16(), 403, "a wrong current password, never 401");
        assert_eq!(weak.as_u16(), 422);
        assert_eq!(refused["limit"], "password");
        assert!(
            matches!(unchanged, passwords::SignInOutcome::Ok(_)),
            "refusals change nothing"
        );
        assert_eq!(changed.as_u16(), 204);
        assert_eq!(kept.as_u16(), 200, "the session that changed it stays");
        assert_eq!(ended.as_u16(), 401, "every other session is revoked");
        assert!(matches!(now_set, passwords::SignInOutcome::Ok(_)));
        assert!(
            queued
                .iter()
                .any(|mail| mail.to == "alice@example.com" && mail.template == "method_added"),
            "{queued:?}"
        );
    }

    #[tokio::test]
    async fn a_locked_account_cannot_change_its_password_and_stays_signed_in() {
        let test = app().await;
        let mut alice = member(&test, "alice", &[]).await;
        let id = user_id(&test, "alice").await;
        passwords::set(
            test.app.accounts().executor(),
            &id,
            "correct horse battery",
            Utc::now(),
        )
        .await
        .expect("password");
        sqlx::query("UPDATE users SET locked_until = now() + interval '1 hour' WHERE id = $1")
            .bind(&id)
            .execute(test.app.accounts().executor())
            .await
            .expect("lock alice");
        let before = hash_of(&test, &id).await;

        // The right current password, but the account is locked.
        let (locked, body) = put_password(
            &test,
            &mut alice,
            json!({"current_password": "correct horse battery", "new_password": "a long new password"}),
        )
        .await
        .parts();
        let (still, _) = alice
            .send(&test, "GET", "/api/v1/me", Payload::Empty)
            .await
            .parts();

        assert_eq!(locked.as_u16(), 403, "never 401: {body}");
        assert_eq!(
            hash_of(&test, &id).await,
            before,
            "the password is unchanged"
        );
        assert_eq!(still.as_u16(), 200, "the session stays");
    }

    #[tokio::test]
    async fn a_first_password_needs_no_current_one_and_keep_sessions_keeps_them() {
        let test = app().await;
        let mut first = member(&test, "alice", &[]).await;
        let mut second = Browser::session_for(&test, "alice").await;

        let (set, _) = put_password(
            &test,
            &mut first,
            json!({"new_password": "a long first password", "keep_sessions": true}),
        )
        .await
        .parts();
        let (_, me) = first
            .send(&test, "GET", "/api/v1/me", Payload::Empty)
            .await
            .parts();
        let (other, _) = second
            .send(&test, "GET", "/api/v1/me", Payload::Empty)
            .await
            .parts();

        assert_eq!(set.as_u16(), 204);
        assert_eq!(me["has_password"], true);
        assert_eq!(other.as_u16(), 200);
    }

    #[tokio::test]
    async fn a_password_change_that_fails_part_way_changes_nothing() {
        let test = app().await;
        let mut first = member(&test, "alice", &[]).await;
        let mut second = Browser::session_for(&test, "alice").await;
        let id = user_id(&test, "alice").await;
        passwords::set(
            test.app.accounts().executor(),
            &id,
            "correct horse battery",
            Utc::now(),
        )
        .await
        .expect("password");
        let before = hash_of(&test, &id).await;
        // Ending the other sessions fails: the new password must not stay.
        fail_on(
            test.app.accounts().executor(),
            "BEFORE DELETE ON user_sessions FOR EACH ROW",
        )
        .await;

        let failed = put_password(
            &test,
            &mut first,
            json!({"current_password": "correct horse battery", "new_password": "a long new password"}),
        )
        .await;
        allow(test.app.accounts().executor(), "user_sessions").await;
        let (other, _) = second
            .send(&test, "GET", "/api/v1/me", Payload::Empty)
            .await
            .parts();

        assert_eq!(
            failed.status,
            StatusCode::INTERNAL_SERVER_ERROR,
            "{}",
            failed.text()
        );
        assert_eq!(hash_of(&test, &id).await, before, "the old password stands");
        assert_eq!(other.as_u16(), 200, "no session ended");
    }

    #[test]
    fn a_password_body_debug_shows_neither_password() {
        let body: PasswordBody = serde_json::from_value(json!({
            "current_password": "old secret words",
            "new_password": "new secret words",
            "keep_sessions": true,
        }))
        .expect("a body");

        let shown = format!("{body:?}");

        assert!(shown.contains("keep_sessions: true"), "{shown}");
        assert!(!shown.contains("secret"), "{shown}");
    }

    #[tokio::test]
    async fn sessions_list_marks_the_current_one_and_revoke_by_prefix() {
        let test = app().await;
        let mut first = member(&test, "alice", &[]).await;
        let mut second = Browser::session_for(&test, "alice").await;

        let (_, listed) = first
            .send(&test, "GET", "/api/v1/me/sessions", Payload::Empty)
            .await
            .parts();
        let sessions = listed["sessions"].as_array().expect("a list").clone();
        let other = sessions
            .iter()
            .find(|session| session["current"] == false)
            .expect("the other session")["id_prefix"]
            .as_str()
            .expect("a prefix")
            .to_string();
        let (short, _) = first
            .send(
                &test,
                "DELETE",
                &format!("/api/v1/me/sessions/{}", &other[..6]),
                Payload::Empty,
            )
            .await
            .parts();
        // A fixed prefix with uppercase A-F: an uppercased real prefix can be
        // all digits (about 0.36% of the time), and then it is valid.
        let (upper, _) = first
            .send(
                &test,
                "DELETE",
                "/api/v1/me/sessions/ABCDEF012345",
                Payload::Empty,
            )
            .await
            .parts();
        let (revoked, _) = first
            .send(
                &test,
                "DELETE",
                &format!("/api/v1/me/sessions/{other}"),
                Payload::Empty,
            )
            .await
            .parts();
        let (ended, _) = second
            .send(&test, "GET", "/api/v1/me", Payload::Empty)
            .await
            .parts();
        let (_, after) = first
            .send(&test, "GET", "/api/v1/me/sessions", Payload::Empty)
            .await
            .parts();

        assert_eq!(sessions.len(), 2);
        assert_eq!(sessions.iter().filter(|s| s["current"] == true).count(), 1);
        // Exactly these fields: never the id or the CSRF token.
        let mut fields: Vec<&str> = sessions[0]
            .as_object()
            .expect("an object")
            .keys()
            .map(String::as_str)
            .collect();
        fields.sort_unstable();
        assert_eq!(
            fields,
            [
                "created_at",
                "current",
                "id_prefix",
                "ip",
                "last_seen_at",
                "user_agent"
            ]
        );
        let text = listed.to_string();
        for secret in [first.cookie(COOKIE), first.csrf.as_deref()] {
            assert!(!text.contains(secret.expect("a secret")), "{text}");
        }
        assert_eq!(short.as_u16(), 404, "a short prefix");
        assert_eq!(upper.as_u16(), 404, "only lowercase hex");
        assert_eq!(revoked.as_u16(), 204);
        assert_eq!(ended.as_u16(), 401);
        assert_eq!(after["sessions"].as_array().map(Vec::len), Some(1));
    }

    #[tokio::test]
    async fn a_session_prefix_shared_by_two_sessions_is_refused() {
        let test = app().await;
        let mut alice = member(&test, "alice", &[]).await;
        let id = user_id(&test, "alice").await;
        for last in [1_u8, 2] {
            let mut hash = vec![0xcd_u8; 32];
            hash[31] = last;
            sqlx::query(
                "INSERT INTO user_sessions \
                     (id_hash, user_id, csrf_token, created_at, last_seen_at, expires_at) \
                 VALUES ($1, $2, '', now(), now(), now() + interval '1 day')",
            )
            .bind(hash)
            .bind(&id)
            .execute(test.app.accounts().executor())
            .await
            .expect("insert a session");
        }

        let (status, body) = alice
            .send(
                &test,
                "DELETE",
                "/api/v1/me/sessions/cdcdcdcdcdcd",
                Payload::Empty,
            )
            .await
            .parts();
        let (_, listed) = alice
            .send(&test, "GET", "/api/v1/me/sessions", Payload::Empty)
            .await
            .parts();

        assert_eq!(status.as_u16(), 409, "{body}");
        assert_eq!(
            listed["sessions"].as_array().map(Vec::len),
            Some(3),
            "none ended"
        );
    }

    #[tokio::test]
    async fn another_users_passkey_identity_and_session_are_404s() {
        let test = app().await;
        let mut alice = member(&test, "alice", &[]).await;
        let mut bob = member(&test, "bob", &[]).await;
        let bob_id = user_id(&test, "bob").await;
        passwords::set(
            test.app.accounts().executor(),
            &bob_id,
            "a long first password",
            Utc::now(),
        )
        .await
        .expect("password");
        let bobs_passkey = add_passkey(&test, &bob_id, "Bob's phone").await;
        identities::link(
            test.app.accounts().executor(),
            &bob_id,
            "example",
            "sub-b",
            "bob@example.com",
            Utc::now(),
        )
        .await
        .expect("link");
        let (_, bobs) = bob
            .send(&test, "GET", "/api/v1/me/sessions", Payload::Empty)
            .await
            .parts();
        let bobs_prefix = bobs["sessions"][0]["id_prefix"]
            .as_str()
            .expect("a prefix")
            .to_string();

        let (rename, _) = alice
            .send(
                &test,
                "PATCH",
                &format!("/api/v1/me/passkeys/{bobs_passkey}"),
                Payload::Json(json!({"name": "mine now"})),
            )
            .await
            .parts();
        let (remove, _) = alice
            .send(
                &test,
                "DELETE",
                &format!("/api/v1/me/passkeys/{bobs_passkey}"),
                Payload::Empty,
            )
            .await
            .parts();
        let (unlink, _) = alice
            .send(
                &test,
                "DELETE",
                "/api/v1/me/identities/example",
                Payload::Empty,
            )
            .await
            .parts();
        let (revoke, _) = alice
            .send(
                &test,
                "DELETE",
                &format!("/api/v1/me/sessions/{bobs_prefix}"),
                Payload::Empty,
            )
            .await
            .parts();
        let (_, alices_passkeys) = alice
            .send(&test, "GET", "/api/v1/me/passkeys", Payload::Empty)
            .await
            .parts();
        let (bob_still, _) = bob
            .send(&test, "GET", "/api/v1/me", Payload::Empty)
            .await
            .parts();
        let (_, bobs_passkeys) = bob
            .send(&test, "GET", "/api/v1/me/passkeys", Payload::Empty)
            .await
            .parts();

        assert_eq!(rename.as_u16(), 404);
        assert_eq!(remove.as_u16(), 404);
        assert_eq!(unlink.as_u16(), 404);
        assert_eq!(revoke.as_u16(), 404);
        assert_eq!(alices_passkeys, json!({"passkeys": []}));
        assert_eq!(bob_still.as_u16(), 200, "bob's session lives");
        assert_eq!(bobs_passkeys["passkeys"][0]["name"], "Bob's phone");
        assert_eq!(methods_of(&test, &bob_id).await, (1, 1), "bob keeps both");
    }

    #[tokio::test]
    async fn passkeys_list_rename_and_remove_while_another_method_remains() {
        let test = app().await;
        let mut alice = member(&test, "alice", &[]).await;
        let id = user_id(&test, "alice").await;
        let laptop = add_passkey(&test, &id, "Laptop").await;
        let phone = add_passkey(&test, &id, "Phone").await;

        let (_, listed) = alice
            .send(&test, "GET", "/api/v1/me/passkeys", Payload::Empty)
            .await
            .parts();
        let (renamed, _) = alice
            .send(
                &test,
                "PATCH",
                &format!("/api/v1/me/passkeys/{laptop}"),
                Payload::Json(json!({"name": "  Work laptop  "})),
            )
            .await
            .parts();
        let (bad_name, bad) = alice
            .send(
                &test,
                "PATCH",
                &format!("/api/v1/me/passkeys/{laptop}"),
                Payload::Json(json!({"name": "a\u{0}b"})),
            )
            .await
            .parts();
        let (removed, _) = alice
            .send(
                &test,
                "DELETE",
                &format!("/api/v1/me/passkeys/{phone}"),
                Payload::Empty,
            )
            .await
            .parts();
        let (last, _) = alice
            .send(
                &test,
                "DELETE",
                &format!("/api/v1/me/passkeys/{laptop}"),
                Payload::Empty,
            )
            .await
            .parts();
        let (_, after) = alice
            .send(&test, "GET", "/api/v1/me/passkeys", Payload::Empty)
            .await
            .parts();

        let mut fields: Vec<&str> = listed["passkeys"][0]
            .as_object()
            .expect("an object")
            .keys()
            .map(String::as_str)
            .collect();
        fields.sort_unstable();
        assert_eq!(
            fields,
            ["created_at", "id", "last_used_at", "name"],
            "no public key"
        );
        assert_eq!(listed["passkeys"][0]["id"], laptop.as_str());
        assert_eq!(renamed.as_u16(), 204);
        assert_eq!(bad_name.as_u16(), 422);
        assert_eq!(bad["limit"], "passkey_name");
        assert_eq!(removed.as_u16(), 204);
        assert_eq!(last.as_u16(), 409, "the last sign-in method stays");
        assert_eq!(after["passkeys"][0]["name"], "Work laptop");
        assert_eq!(after["passkeys"].as_array().map(Vec::len), Some(1));
    }

    #[tokio::test]
    async fn sign_ins_list_the_users_recent_events_newest_first() {
        let test = app().await;
        let mut alice = member(&test, "alice", &[]).await;
        member(&test, "bob", &[]).await;
        let id = user_id(&test, "alice").await;
        let bob_id = user_id(&test, "bob").await;
        let earlier = Utc::now() - TimeDelta::minutes(5);
        let pool = test.app.accounts().executor();
        sign_in_events::record(
            pool,
            Some(&id),
            Method::Password,
            Outcome::Failed,
            None,
            earlier,
        )
        .await
        .expect("record");
        sign_in_events::record(
            pool,
            Some(&id),
            Method::Passkey,
            Outcome::Ok,
            None,
            Utc::now(),
        )
        .await
        .expect("record");
        sign_in_events::record(
            pool,
            Some(&bob_id),
            Method::Oidc,
            Outcome::Ok,
            None,
            Utc::now(),
        )
        .await
        .expect("record");

        let (status, body) = alice
            .send(&test, "GET", "/api/v1/me/sign-ins", Payload::Empty)
            .await
            .parts();

        assert_eq!(status.as_u16(), 200, "{body}");
        let events = body["sign_ins"].as_array().expect("a list");
        assert_eq!(events.len(), 2, "only alice's: {body}");
        assert_eq!(events[0]["method"], "passkey");
        assert_eq!(events[0]["outcome"], "ok");
        assert_eq!(events[1]["method"], "password");
        assert_eq!(events[1]["outcome"], "failed");
        assert_eq!(events[1]["ip"], serde_json::Value::Null);
    }

    #[tokio::test]
    async fn identities_unlink_unless_last_and_passkey_routes_answer_404_for_unknown_ids() {
        let test = app().await;
        let mut alice = member(&test, "alice", &[]).await;
        let id = user_id(&test, "alice").await;
        identities::link(
            test.app.accounts().executor(),
            &id,
            "example",
            "sub-1",
            "alice@example.com",
            Utc::now(),
        )
        .await
        .expect("link");

        let (_, listed) = alice
            .send(&test, "GET", "/api/v1/me/identities", Payload::Empty)
            .await
            .parts();
        let (last, _) = alice
            .send(
                &test,
                "DELETE",
                "/api/v1/me/identities/example",
                Payload::Empty,
            )
            .await
            .parts();
        passwords::set(
            test.app.accounts().executor(),
            &id,
            "a long first password",
            Utc::now(),
        )
        .await
        .expect("password");
        // A NUL, which Postgres refuses, is an unknown provider, not a 500.
        let (malformed, _) = alice
            .send(
                &test,
                "DELETE",
                "/api/v1/me/identities/ex%00ample",
                Payload::Empty,
            )
            .await
            .parts();
        let (unlinked, _) = alice
            .send(
                &test,
                "DELETE",
                "/api/v1/me/identities/example",
                Payload::Empty,
            )
            .await
            .parts();
        let (again, _) = alice
            .send(
                &test,
                "DELETE",
                "/api/v1/me/identities/example",
                Payload::Empty,
            )
            .await
            .parts();
        let (_, passkeys) = alice
            .send(&test, "GET", "/api/v1/me/passkeys", Payload::Empty)
            .await
            .parts();
        let (rename, _) = alice
            .send(
                &test,
                "PATCH",
                "/api/v1/me/passkeys/AAAA",
                Payload::Json(json!({"name": "phone"})),
            )
            .await
            .parts();
        let (remove, _) = alice
            .send(&test, "DELETE", "/api/v1/me/passkeys/AAAA", Payload::Empty)
            .await
            .parts();
        let (not_base64, _) = alice
            .send(
                &test,
                "DELETE",
                "/api/v1/me/passkeys/%00%21",
                Payload::Empty,
            )
            .await
            .parts();

        assert_eq!(listed["identities"][0]["provider"], "example");
        assert_eq!(
            listed["identities"][0]["email_at_link"],
            "alice@example.com"
        );
        assert!(listed["identities"][0].get("subject").is_none(), "{listed}");
        assert_eq!(
            listed["providers"],
            json!([]),
            "this app configures no provider"
        );
        assert_eq!(last.as_u16(), 409, "the last sign-in method stays");
        assert_eq!(malformed.as_u16(), 404);
        assert_eq!(unlinked.as_u16(), 204);
        assert_eq!(again.as_u16(), 404);
        assert_eq!(passkeys, json!({"passkeys": []}));
        assert_eq!(rename.as_u16(), 404);
        assert_eq!(remove.as_u16(), 404);
        assert_eq!(not_base64.as_u16(), 404);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn two_removals_at_once_leave_the_last_sign_in_method() {
        let test = Arc::new(app().await);
        let first = member(&test, "alice", &[]).await;
        let id = user_id(&test, "alice").await;
        let passkey = add_passkey(&test, &id, "Phone").await;
        identities::link(
            test.app.accounts().executor(),
            &id,
            "example",
            "sub-1",
            "alice@example.com",
            Utc::now(),
        )
        .await
        .expect("link");
        // Started before alice's row is held: a session insert takes that
        // row `FOR SHARE`, so it would wait on the holder below forever.
        let second = Browser::session_for(&test, "alice").await;
        let pool = test.app.accounts().executor().clone();
        // Hold alice's row, so both removals are queued on it before either
        // counts her methods: each would see two without the lock.
        let mut holder = pool.begin().await.expect("begin");
        sqlx::query("SELECT 1 FROM users WHERE id = $1 FOR NO KEY UPDATE")
            .bind(&id)
            .execute(&mut *holder)
            .await
            .expect("hold alice");
        // `tokio::spawn` runs each removal on its own task, like
        // `asyncio.create_task`; `move` hands each owned copies.
        let remove = |mut browser: Browser, uri: String| {
            let test = Arc::clone(&test);
            tokio::spawn(async move {
                browser
                    .send(&test, "DELETE", &uri, Payload::Empty)
                    .await
                    .status
            })
        };
        let passkey_removal = remove(first, format!("/api/v1/me/passkeys/{passkey}"));
        let identity_removal = remove(second, "/api/v1/me/identities/example".to_string());
        // Bounded, and the holder is released before any failure is
        // reported, so a broken lock order fails fast instead of hanging.
        let queued = timeout(BOUND, wait_for_lock_waiters(&pool, 2)).await;
        holder.commit().await.expect("release alice");
        queued.expect("both removals to queue on alice's row within 30 s");
        let passkey_status = timeout(BOUND, passkey_removal)
            .await
            .expect("the passkey removal to finish within 30 s")
            .expect("the passkey task");
        let identity_status = timeout(BOUND, identity_removal)
            .await
            .expect("the identity removal to finish within 30 s")
            .expect("the identity task");
        let mut statuses = [passkey_status.as_u16(), identity_status.as_u16()];
        statuses.sort_unstable();

        assert_eq!(statuses, [204, 409], "exactly one removal passes");
        let (passkeys, identities) = methods_of(&test, &id).await;
        assert_eq!(passkeys + identities, 1, "one way to sign in remains");
    }

    /// `DELETE /api/v1/me` with this body.
    async fn delete_me(test: &TestApp, browser: &mut Browser, body: serde_json::Value) -> Reply {
        browser
            .send(test, "DELETE", "/api/v1/me", Payload::Json(body))
            .await
    }

    /// Creates `name` with `name@example.com` and [`PASSWORD`], signed in.
    async fn with_password(test: &TestApp, name: &str) -> (String, Browser) {
        let email = format!("{name}@example.com");
        let user =
            crate::http::api::testing::user_with_password(test, name, &email, Some(PASSWORD)).await;
        (user.id, Browser::signed_in(test, &email, PASSWORD).await)
    }

    /// A password the deletion tests sign in with.
    const PASSWORD: &str = "violet-lantern-orbit-42";

    #[tokio::test]
    async fn a_session_deletes_its_account_with_the_current_password_and_is_signed_out() {
        // Arrange
        let test = app().await;
        let (id, mut browser) = with_password(&test, "alice").await;
        // A passkey ceremony this browser started and left (Confirm with a
        // passkey, then the password instead).
        browser.add_cookie(CEREMONY_COOKIE, "left-over-ceremony");

        // Act
        let deleted = delete_me(&test, &mut browser, json!({"password": PASSWORD})).await;
        let after = browser
            .send(&test, "GET", "/api/v1/me", Payload::Empty)
            .await;

        // Assert: 204 clearing the session cookie; the user and every
        // session of theirs are gone, so the next request is signed out.
        assert_eq!(deleted.status, StatusCode::NO_CONTENT, "{}", deleted.text());
        let cleared = deleted
            .set_cookie(COOKIE)
            .expect("the session cookie is cleared");
        assert!(cleared.contains("Max-Age=0"), "{cleared}");
        let ceremony = deleted
            .set_cookie(CEREMONY_COOKIE)
            .expect("the ceremony cookie is cleared too");
        assert!(ceremony.contains("Max-Age=0"), "{ceremony}");
        assert_eq!(browser.cookie(CEREMONY_COOKIE), None);
        assert_eq!(browser.cookie(COOKIE), None);
        assert_eq!(after.status, StatusCode::UNAUTHORIZED, "{}", after.text());
        let left: i64 = sqlx::query_scalar(
            "SELECT (SELECT count(*) FROM users WHERE id = $1) \
                  + (SELECT count(*) FROM user_sessions WHERE user_id = $1)",
        )
        .bind(&id)
        .fetch_one(test.app.accounts().executor())
        .await
        .expect("count what is left");
        assert_eq!(left, 0);
        let entries: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM audit_entries \
             WHERE action = 'user.deleted' AND actor_person_id = target_person_id",
        )
        .fetch_one(test.app.accounts().executor())
        .await
        .expect("count the entries");
        assert_eq!(entries, 1, "recorded with the person as the actor");
    }

    #[tokio::test]
    async fn a_deletion_without_valid_reauthentication_keeps_the_account() {
        let test = app().await;
        let (id, mut browser) = with_password(&test, "alice").await;
        let keys = keys(&test).await;

        let wrong = delete_me(&test, &mut browser, json!({"password": "not the password"})).await;
        let none = delete_me(&test, &mut browser, json!({})).await;
        let both = delete_me(
            &test,
            &mut browser,
            json!({"password": PASSWORD, "passkey": null}),
        )
        .await;
        let (bearer, answer) = send(
            &test,
            "DELETE",
            "/api/v1/me",
            Some(&keys.admin),
            Some(json!({"password": PASSWORD})),
        )
        .await;
        let mut stranger = Browser::default();
        let anonymous = delete_me(&test, &mut stranger, json!({"password": PASSWORD})).await;

        // A wrong password is a 403 (never a 401, which would sign the
        // console out), with its reason.
        assert_eq!(wrong.status, StatusCode::FORBIDDEN, "{}", wrong.text());
        assert!(
            wrong.text().contains("the password is incorrect"),
            "{}",
            wrong.text()
        );
        assert_eq!(none.status, StatusCode::BAD_REQUEST, "{}", none.text());
        // `"passkey": null` is no passkey, so this is a password alone.
        assert_eq!(both.status, StatusCode::NO_CONTENT, "{}", both.text());
        assert_eq!(bearer.as_u16(), 403, "{answer}");
        assert_eq!(anonymous.status, StatusCode::UNAUTHORIZED);
        // The 403 and 400 left the account; only the last request deleted it.
        let gone: i64 = sqlx::query_scalar("SELECT count(*) FROM users WHERE id = $1")
            .bind(&id)
            .fetch_one(test.app.accounts().executor())
            .await
            .expect("count");
        assert_eq!(gone, 0);
    }

    #[tokio::test]
    async fn a_body_with_two_proofs_or_a_false_reauthentication_is_400_and_keeps_the_account() {
        let test = app().await;
        let (id, mut browser) = with_password(&test, "alice").await;

        let two = delete_me(
            &test,
            &mut browser,
            json!({"password": PASSWORD, "oidc_reauth": true}),
        )
        .await;
        let off = delete_me(&test, &mut browser, json!({"oidc_reauth": false})).await;
        // OIDC is off in this app, so there is nothing to take.
        let without_oidc = delete_me(&test, &mut browser, json!({"oidc_reauth": true})).await;

        assert_eq!(two.status, StatusCode::BAD_REQUEST, "{}", two.text());
        assert_eq!(off.status, StatusCode::BAD_REQUEST, "{}", off.text());
        assert_eq!(
            without_oidc.status,
            StatusCode::NOT_FOUND,
            "{}",
            without_oidc.text()
        );
        let kept: i64 = sqlx::query_scalar("SELECT count(*) FROM users WHERE id = $1")
            .bind(&id)
            .fetch_one(test.app.accounts().executor())
            .await
            .expect("count");
        assert_eq!(kept, 1);
    }

    #[tokio::test]
    async fn a_wrong_password_keeps_everything_and_counts_toward_the_lock() {
        let test = app().await;
        let (id, mut browser) = with_password(&test, "alice").await;

        let wrong = delete_me(&test, &mut browser, json!({"password": "not the password"})).await;
        let still = browser
            .send(&test, "GET", "/api/v1/me", Payload::Empty)
            .await;

        assert_eq!(wrong.status, StatusCode::FORBIDDEN);
        assert_eq!(still.status, StatusCode::OK, "still signed in");
        let failed: i32 = sqlx::query_scalar("SELECT failed_sign_ins FROM users WHERE id = $1")
            .bind(&id)
            .fetch_one(test.app.accounts().executor())
            .await
            .expect("read the counter");
        assert_eq!(failed, 1, "the sign-in lockout counts it");
    }

    #[tokio::test]
    async fn the_last_admin_user_is_refused_with_the_reason() {
        let test = app().await;
        let (id, _) = with_password(&test, "alice").await;
        users::set_admin(
            test.app.accounts().executor(),
            "alice",
            AdminChange {
                on: true,
                allow_last: true,
            },
            &AuditActor::cli(),
            Utc::now(),
        )
        .await
        .expect("make alice the only admin");
        // Setting the flag ended her sessions: she signs in again.
        let mut browser = Browser::signed_in(&test, "alice@example.com", PASSWORD).await;

        let refused = delete_me(&test, &mut browser, json!({"password": PASSWORD})).await;

        assert_eq!(refused.status, StatusCode::CONFLICT, "{}", refused.text());
        assert_eq!(refused.json()["error"], "Refused");
        assert!(
            refused.text().contains("it is the last admin user"),
            "{}",
            refused.text()
        );
        let kept: i64 = sqlx::query_scalar("SELECT count(*) FROM users WHERE id = $1")
            .bind(&id)
            .fetch_one(test.app.accounts().executor())
            .await
            .expect("count");
        assert_eq!(kept, 1);
    }

    #[tokio::test]
    async fn a_personal_team_that_owns_a_catalog_refuses_the_deletion() {
        let test = app().await;
        let (id, mut browser) = with_password(&test, "alice").await;
        sqlx::query(
            "UPDATE catalogs SET owner_team_id = (SELECT id FROM teams WHERE name = 'alice') \
             WHERE name = 'main'",
        )
        .execute(test.app.accounts().executor())
        .await
        .expect("give alice's team main");

        let refused = delete_me(&test, &mut browser, json!({"password": PASSWORD})).await;

        assert_eq!(refused.status, StatusCode::CONFLICT, "{}", refused.text());
        assert!(
            refused.json()["message"]
                .as_str()
                .unwrap_or_default()
                .contains("owns catalog(s) \"main\""),
            "{}",
            refused.text()
        );
        let kept: i64 = sqlx::query_scalar("SELECT count(*) FROM users WHERE id = $1")
            .bind(&id)
            .fetch_one(test.app.accounts().executor())
            .await
            .expect("count");
        assert_eq!(kept, 1);
    }
}
