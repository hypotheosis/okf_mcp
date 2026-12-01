//! Console sessions over HTTP (spec "Sessions"): the `okf_session` cookie,
//! the CSRF rule, the client address, and `require_principal`, the
//! `/api/v1` middleware that admits a bearer credential or a session
//! cookie. MCP and the archive routes keep bearer-only `require_key`, so a
//! cookie never reaches them.
//!
//! A session's principal is built on every request from the user cache (the
//! user's admin flag and ceiling as they are now), never from what
//! was read at sign-in: the flag can change between the password check and
//! the session's first request.

use std::fmt::Write as _;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{ConnectInfo, Request, State};
use axum::http::request::Parts;
use axum::http::{header, Extensions, HeaderMap, HeaderValue, Method};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, Utc};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

use crate::app::App;
use crate::auth::{authenticate, credential, refuse, AuthFailure, Principal};
use crate::config::AuthConfig;
use crate::error::OkfError;
use crate::http::requester::ClientIp;
use crate::http::AppError;
use crate::store::passwords::PasswordStamp;
use crate::store::user_sessions::{self, NewSession, SessionStart};
use crate::store::users::UserAuth;
use crate::telemetry::subscriber::split_event;

/// The session cookie (plan Decision 9).
pub const COOKIE: &str = "okf_session";

/// The header a cookie-authenticated write must carry, equal to the
/// session's CSRF token.
pub const CSRF_HEADER: &str = "x-okf-csrf";

/// The header that names, opaquely, the account an `/api/v1` answer was
/// made for (a user for a session, the key for a bearer credential), so the
/// mobile reader's worker never files one account's answers under another's.
pub const ACCOUNT_HEADER: &str = "x-okf-account";

/// Whose answer an `/api/v1` response is, for [`account_tag`]. A user id
/// and a key id live in different namespaces, so each variant hashes under
/// its own prefix and a key named like a user's id never shares its tag.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Account<'a> {
    /// A console session's user, by user id.
    User(&'a str),
    /// A bearer credential (API key or OAuth grant), by key id.
    Key(&'a str),
}

/// An opaque, stable tag for `account`: 16 hex digits of SHA-256 of a
/// prefixed id, so the header names no user and no key, and carries no
/// secret (an id is never a credential).
///
/// # Arguments
/// * `account` - the session's user or the bearer credential's key.
///
/// # Returns
/// The header value.
#[tracing::instrument(level = "trace", skip_all)]
pub(crate) fn account_tag(account: Account<'_>) -> HeaderValue {
    // `match` on the enum is exhaustive: a new kind of account must pick
    // its own prefix.
    let prefixed = match account {
        Account::User(id) => format!("okf-account:user:{id}"),
        Account::Key(id) => format!("okf-account:key:{id}"),
    };
    let digest = Sha256::digest(prefixed.as_bytes());
    // The first 8 bytes as 16 lowercase hex digits, appended to one
    // preallocated `String` (Python: `hexdigest()[:16]`).
    let hex = digest
        .iter()
        .take(8)
        .fold(String::with_capacity(16), |mut hex, byte| {
            // `write!` into a `String` cannot fail; `let _` drops the `Ok`.
            let _ = write!(hex, "{byte:02x}");
            hex
        });
    HeaderValue::from_str(&hex).expect("hex digits are a valid header value")
}

/// A cookie's `SameSite` attribute.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SameSite {
    /// Sent on top-level navigations from other sites (the session cookie,
    /// so a link to the console arrives signed in; and the OIDC flow cookie,
    /// which the provider's redirect must carry).
    Lax,
    /// Never sent from another site (the passkey ceremony cookie).
    Strict,
}

impl SameSite {
    /// The attribute's value.
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(
            uninstrumented_fn,
            reason = "trivial accessor or conversion: returns or maps a value, a span would record nothing new"
        )
    )]
    fn as_str(self) -> &'static str {
        match self {
            Self::Lax => "Lax",
            Self::Strict => "Strict",
        }
    }
}

/// The console session a cookie-authenticated request came with, put in
/// the request's extensions next to its `Arc<Principal>`. Routes that act
/// on "the other sessions" (sign-out, passkeys, password change) read it.
#[derive(Clone)]
pub struct ConsoleSession {
    /// The raw session id (the cookie's value).
    pub id: String,
    /// Its CSRF token.
    pub csrf: String,
    /// When it ends regardless of activity.
    pub expires_at: DateTime<Utc>,
}

#[cfg(test)]
impl ConsoleSession {
    /// A session for tests that only need one to be present.
    pub(crate) fn for_test() -> Self {
        Self {
            id: "test-session".to_string(),
            csrf: "test-csrf".to_string(),
            expires_at: Utc::now(),
        }
    }
}

// Written by hand, not derived (Python's `__repr__`), so a stray `{:?}`
// never prints the id or the token.
impl std::fmt::Debug for ConsoleSession {
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(
            uninstrumented_fn,
            reason = "Display/Debug impl: runs while the subscriber formats an event"
        )
    )]
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ConsoleSession")
            .field("id", &"<redacted>")
            .field("csrf", &"<redacted>")
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

/// The client's address (plan Decision 7).
///
/// # Arguments
/// * `request_parts` - the request (its `ConnectInfo` extension and headers).
/// * `config` - `[auth]`, for `trusted_proxy_header`.
///
/// # Returns
/// With `trusted_proxy_header` set, the last address in the last such
/// header (the one the trusted proxy appended); otherwise, or when that
/// header is missing or unreadable, the peer address. Without the setting
/// no header is read at all: a client could write any value there. `None`
/// without `ConnectInfo` (in-process `oneshot` tests).
#[cfg_attr(
    dylint_lib = "hyp_tracing",
    allow(
        uninstrumented_fn,
        reason = "trivial accessor or conversion: returns or maps a value, a span would record nothing new"
    )
)]
pub fn client_ip(request_parts: &Parts, config: &AuthConfig) -> Option<IpAddr> {
    request_ip(&request_parts.extensions, &request_parts.headers, config)
}

/// [`client_ip`] from a request's extensions and headers, for middleware
/// that holds the whole `Request` rather than its `Parts`.
///
/// # Arguments
/// * `extensions` - the request's extensions (its `ConnectInfo`).
/// * `headers` - its headers.
/// * `config` - `[auth]`, for `trusted_proxy_header`.
///
/// # Returns
/// As [`client_ip`].
#[tracing::instrument(level = "debug", skip_all)]
pub fn request_ip(
    extensions: &Extensions,
    headers: &HeaderMap,
    config: &AuthConfig,
) -> Option<IpAddr> {
    let peer = extensions
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ConnectInfo(address)| address.ip());
    // `let ... else`: without a trusted header, the peer is the client.
    let Some(name) = config.trusted_proxy_header.as_deref() else {
        return peer;
    };
    forwarded_ip(headers, name).or(peer)
}

/// Records the client address in the request's extensions as a
/// [`ClientIp`], for the audit log's [`Requester`](crate::http::requester::Requester).
///
/// # Arguments
/// * `app` - the shared state (its `[auth]` config).
/// * `request` - the request, before it is passed on.
#[cfg_attr(
    dylint_lib = "hyp_tracing",
    allow(
        uninstrumented_fn,
        reason = "trivial accessor or conversion: returns or maps a value, a span would record nothing new"
    )
)]
pub(crate) fn insert_client_ip(app: &App, request: &mut Request) {
    let ip = request_ip(request.extensions(), request.headers(), &app.config().auth);
    request.extensions_mut().insert(ClientIp(ip));
}

/// The last hop of the last `name` header. Earlier entries were written by
/// the client (or proxies before ours) and prove nothing.
#[cfg_attr(
    dylint_lib = "hyp_tracing",
    allow(
        uninstrumented_fn,
        reason = "trivial accessor or conversion: returns or maps a value, a span would record nothing new"
    )
)]
fn forwarded_ip(headers: &HeaderMap, name: &str) -> Option<IpAddr> {
    let value = headers.get_all(name).iter().next_back()?.to_str().ok()?;
    value.rsplit(',').next()?.trim().parse().ok()
}

/// A cookie's value from the request's `Cookie` headers.
///
/// # Arguments
/// * `headers` - the request's headers.
/// * `name` - the cookie's name.
///
/// # Returns
/// The value, or `None` when absent or empty.
// `<'a>`: the returned `&str` borrows from `headers`, so it lives as long
// as they do (no copy is made).
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) fn cookie<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(';'))
        .find_map(|pair| {
            let (key, value) = pair.trim().split_once('=')?;
            (key == name && !value.is_empty()).then_some(value)
        })
}

/// One `Set-Cookie` value: `HttpOnly`, `Path=/`, `Secure` when asked.
///
/// # Arguments
/// * `name` - the cookie.
/// * `value` - its value (base64url from `keys::generate_with`, or empty to clear).
/// * `max_age` - its lifetime; zero clears it.
/// * `same_site` - its `SameSite`.
/// * `secure` - add `Secure` ([`secure_cookies`]).
///
/// # Returns
/// The header value.
///
/// # Panics
/// If `name` or `value` is not a valid header value: callers pass constants
/// and base64url, so that is a bug.
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) fn set_cookie(
    name: &str,
    value: &str,
    max_age: Duration,
    same_site: SameSite,
    secure: bool,
) -> HeaderValue {
    let secure = if secure { "; Secure" } else { "" };
    HeaderValue::from_str(&format!(
        "{name}={value}; Max-Age={}; Path=/; HttpOnly; SameSite={}{secure}",
        max_age.as_secs(),
        same_site.as_str(),
    ))
    .expect("cookie names and base64url values are valid header values")
}

/// Whether cookies get `Secure`: when `public_url` is `https` (plan
/// Decision 15; tests run on `http://127.0.0.1`).
///
/// # Arguments
/// * `app` - the shared state.
///
/// # Returns
/// `true` for an `https` `public_url`.
#[cfg_attr(
    dylint_lib = "hyp_tracing",
    allow(
        uninstrumented_fn,
        reason = "trivial accessor or conversion: returns or maps a value, a span would record nothing new"
    )
)]
pub(crate) fn secure_cookies(app: &App) -> bool {
    app.config()
        .public_url
        .as_deref()
        .is_some_and(|url| url.starts_with("https://"))
}

/// Appends every header of `extra` to `target`, keeping repeated names
/// (`HeaderMap::extend` would replace an existing `Set-Cookie`).
///
/// # Arguments
/// * `target` - the headers to add to.
/// * `extra` - the headers to add.
#[cfg_attr(
    dylint_lib = "hyp_tracing",
    allow(
        uninstrumented_fn,
        reason = "trivial accessor or conversion: returns or maps a value, a span would record nothing new"
    )
)]
pub(crate) fn append_all(target: &mut HeaderMap, extra: &HeaderMap) {
    for (name, value) in extra {
        target.append(name.clone(), value.clone());
    }
}

/// Does the request carry the session's CSRF token? Compared in constant
/// time.
#[cfg_attr(
    dylint_lib = "hyp_tracing",
    allow(
        uninstrumented_fn,
        reason = "trivial accessor or conversion: returns or maps a value, a span would record nothing new"
    )
)]
fn csrf_matches(headers: &HeaderMap, expected: &str) -> bool {
    headers
        .get(CSRF_HEADER)
        .is_some_and(|value| value.as_bytes().ct_eq(expected.as_bytes()).into())
}

/// Methods that change nothing, so need no CSRF header.
#[cfg_attr(
    dylint_lib = "hyp_tracing",
    allow(
        uninstrumented_fn,
        reason = "trivial accessor or conversion: returns or maps a value, a span would record nothing new"
    )
)]
fn is_safe_method(method: &Method) -> bool {
    matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS)
}

/// A user's sign-in identity, from the user cache (which reads a user it
/// does not hold yet from the database).
///
/// # Arguments
/// * `app` - the shared state.
/// * `user_id` - the user's id.
///
/// # Returns
/// The user, or `None` once deleted.
///
/// # Errors
/// [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn session_user(app: &App, user_id: &str) -> Result<Option<UserAuth>, OkfError> {
    Ok(app
        .credentials()
        .user(user_id)
        .await?
        .map(|user| user.auth.clone()))
}

/// The user of the console session this request's cookie names, for a
/// route outside `/api/v1` (Task 11's `/oauth/authorize`), which
/// [`require_principal`] does not cover. It touches the session as the
/// middleware does.
///
/// # Arguments
/// * `app` - the shared state.
/// * `headers` - the request's headers.
///
/// # Returns
/// The user, or `None` without a cookie, for an ended session, or once the
/// user is gone.
///
/// # Errors
/// [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn signed_in_user(
    app: &App,
    headers: &HeaderMap,
) -> Result<Option<UserAuth>, OkfError> {
    let Some(id) = cookie(headers, COOKIE) else {
        return Ok(None);
    };
    let idle = app.settings().console_session_idle;
    match user_sessions::touch(app.accounts().executor(), id, idle, app.clock().now()).await? {
        Some(row) => session_user(app, &row.user_id).await,
        None => Ok(None),
    }
}

/// The principal of a live session's user, built now from the user cache
/// (which reads a user it does not hold yet from the database).
///
/// # Errors
/// [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all)]
async fn session_principal(app: &App, user_id: &str) -> Result<Option<Principal>, OkfError> {
    app.session_principal(user_id).await
}

/// axum middleware for `/api/v1`: a bearer credential, else a session
/// cookie (with [`CSRF_HEADER`] on anything but GET, HEAD and OPTIONS).
/// Inserts the `Arc<Principal>` and, for a cookie, the [`ConsoleSession`]
/// into the request's extensions. Every answer the route gives carries
/// [`ACCOUNT_HEADER`] (`account_tag`); the refusals this middleware gives
/// itself (401, 403, 500) do not.
///
/// # Arguments
/// * `app` - the shared state (the layer's state).
/// * `request` - the incoming request.
/// * `next` - the rest of the stack.
///
/// # Returns
/// The route's response, with [`ACCOUNT_HEADER`]; 401 with the challenge (a dead session cookie is answered with the 401 alone, never cleared: see the comment at the first lookup);
/// 403 for a cookie write without the CSRF token; 500 if a lookup fails.
// Used as `axum::middleware::from_fn_with_state(app, require_principal)`;
// axum fills each argument from the request (the extractor pattern).
#[tracing::instrument(level = "debug", skip_all)]
pub async fn require_principal(
    State(app): State<Arc<App>>,
    mut request: Request,
    next: Next,
) -> Response {
    // A bearer credential wins and the cookie is not read at all (spec
    // "Bearer and cookie"); a bad bearer is a 401 even beside a good cookie.
    // The borrowed token ends with this expression, before `request` changes.
    let mut header_failure = AuthFailure::Missing;
    let presented = match credential(request.headers()) {
        Ok(token) => Some(authenticate(&app, token).await),
        // No bearer credential: a cookie may still do. What is said about
        // the header is kept for a 401 without one.
        Err(failure) => {
            header_failure = failure;
            None
        }
    };
    match presented {
        Some(Ok(Ok(principal))) => {
            split_event!(
                debug,
                {},
                { key = %principal.key_id, },
                "authenticated"
            );
            crate::auth::record_on_request_span(request.extensions(), &principal);
            // Taken before `principal` moves into the extensions.
            let tag = account_tag(Account::Key(&principal.key_id));
            request.extensions_mut().insert(principal);
            insert_client_ip(&app, &mut request);
            let mut response = next.run(request).await;
            response.headers_mut().insert(ACCOUNT_HEADER, tag);
            return response;
        }
        Some(Ok(Err(failure))) => return refuse(&app, request.extensions(), failure),
        // `AppError` logs it and answers 500 without detail.
        Some(Err(error)) => return AppError(error).into_response(),
        None => {}
    }
    // An owned copy: the request is changed below, which ends the borrow.
    let Some(id) = cookie(request.headers(), COOKIE).map(str::to_string) else {
        return refuse(&app, request.extensions(), header_failure);
    };
    let idle = app.settings().console_session_idle;
    let row =
        match user_sessions::touch(app.accounts().executor(), &id, idle, app.clock().now()).await {
            Ok(Some(row)) => row,
            // No live session: a 401 and nothing else. It must not clear
            // the cookie: this request may have been sent before the
            // browser signed in again from another tab, and its answer can
            // arrive after the new sign-in's `Set-Cookie`, which a clear
            // would then remove (issue #1212). A cookie cannot be cleared
            // "only if it still has this value", so the dead one is left
            // for the next sign-in (same name and path: it overwrites) or
            // its own `Max-Age`. It authenticates nothing (sessions are
            // looked up by the hash of the id, and the row is gone).
            Ok(None) => return refuse(&app, request.extensions(), AuthFailure::Unknown),
            Err(error) => return AppError(error).into_response(),
        };
    if !is_safe_method(request.method()) && !csrf_matches(request.headers(), &row.csrf) {
        return AppError(OkfError::Forbidden {
            reason: "a console write needs its session's X-OKF-CSRF header; reload the console"
                .to_string(),
        })
        .into_response();
    }
    let principal = match session_principal(&app, &row.user_id).await {
        Ok(Some(principal)) => principal,
        // The session's user is gone: the same 401, and no clear (above).
        Ok(None) => return refuse(&app, request.extensions(), AuthFailure::Unknown),
        Err(error) => return AppError(error).into_response(),
    };
    split_event!(
        debug,
        {},
        { key = %principal.key_id, },
        "authenticated by a console session"
    );
    crate::auth::record_on_request_span(request.extensions(), &principal);
    // The session's user is the account this answer is for.
    let tag = account_tag(Account::User(&row.user_id));
    request.extensions_mut().insert(Arc::new(principal));
    request.extensions_mut().insert(ConsoleSession {
        id,
        csrf: row.csrf,
        expires_at: row.expires_at,
    });
    insert_client_ip(&app, &mut request);
    let mut response = next.run(request).await;
    response.headers_mut().insert(ACCOUNT_HEADER, tag);
    response
}

/// Starts a console session: a new random id (never the one the browser
/// had: rotation), stored only as its hash, and the cookie.
///
/// # Arguments
/// * `app` - the shared state.
/// * `user` - the user who signed in (only its id is used: the session's
///   level is read from the key cache on each request).
/// * `ip` - their address, if known.
/// * `user_agent` - their `User-Agent` (the store keeps 256 characters).
///
/// # Returns
/// The `Set-Cookie` header and the new session (id and CSRF token).
///
/// # Errors
/// [`OkfError::Database`]; [`OkfError::Io`] if the random source fails;
/// [`OkfError::LimitExceeded`] for an absolute lifetime past the calendar;
/// [`OkfError::Unauthenticated`] once the user is gone.
#[tracing::instrument(level = "debug", skip_all)]
pub async fn start_session(
    app: &App,
    user: &UserAuth,
    ip: Option<IpAddr>,
    user_agent: &str,
) -> Result<(HeaderMap, NewSession), OkfError> {
    start_session_with(app, user, None, ip, user_agent).await
}

/// [`start_session`], for a password sign-in: the session is refused if the
/// user's password changed after `password` was checked (a reset racing
/// the sign-in; `user_sessions::start`).
///
/// # Arguments
/// * `app` - the shared state.
/// * `user` - the user who signed in.
/// * `password` - the hash their password matched, or `None` for the
///   other sign-in methods.
/// * `ip` - their address, if known.
/// * `user_agent` - their `User-Agent`.
///
/// # Returns
/// The `Set-Cookie` header and the new session.
///
/// # Errors
/// As [`start_session`], and [`OkfError::Unauthenticated`] when the user
/// is gone or the password changed meanwhile.
#[tracing::instrument(level = "debug", skip_all)]
pub async fn start_session_with(
    app: &App,
    user: &UserAuth,
    password: Option<&PasswordStamp>,
    ip: Option<IpAddr>,
    user_agent: &str,
) -> Result<(HeaderMap, NewSession), OkfError> {
    let absolute = app.settings().console_session_absolute;
    let request = SessionStart {
        user_id: &user.id,
        ip,
        user_agent,
        absolute,
        now: app.clock().now(),
        password,
    };
    let session = user_sessions::start(app.accounts().executor(), &request).await?;
    Ok((session_cookie(app, &user.id, &session, absolute), session))
}

/// The `Set-Cookie` header for a session just started, and its log line
/// (the user's id only).
///
/// # Arguments
/// * `app` - the shared state (for `Secure`).
/// * `user_id` - whose session.
/// * `session` - the new session.
/// * `absolute` - its lifetime (`console_session_absolute`).
///
/// # Returns
/// The header.
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) fn session_cookie(
    app: &App,
    user_id: &str,
    session: &NewSession,
    absolute: Duration,
) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::SET_COOKIE,
        set_cookie(
            COOKIE,
            &session.id,
            absolute,
            SameSite::Lax,
            secure_cookies(app),
        ),
    );
    // The user's id only: never the session id or its token.
    tracing::info!(user = %user_id, "console session started");
    headers
}

/// The `Set-Cookie` header that removes the session cookie.
///
/// # Arguments
/// * `app` - the shared state (for `Secure`).
///
/// # Returns
/// The header.
#[tracing::instrument(level = "debug", skip_all)]
pub fn clear_cookie(app: &App) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::SET_COOKIE,
        set_cookie(
            COOKIE,
            "",
            Duration::ZERO,
            SameSite::Lax,
            secure_cookies(app),
        ),
    );
    headers
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::AuthConfig;

    fn parts(peer: Option<&str>, forwarded: &[&str]) -> Parts {
        // `axum::extract::Request` (imported above) is `Request<Body>`;
        // `builder()` lives on `http::Request<()>`.
        let mut builder = axum::http::Request::builder().uri("/signin");
        for value in forwarded {
            builder = builder.header("x-forwarded-for", *value);
        }
        let (mut parts, ()) = builder.body(()).expect("a request").into_parts();
        if let Some(peer) = peer {
            parts
                .extensions
                .insert(ConnectInfo(peer.parse::<SocketAddr>().expect("an address")));
        }
        parts
    }

    fn behind_proxy() -> AuthConfig {
        AuthConfig {
            trusted_proxy_header: Some("x-forwarded-for".to_string()),
            ..AuthConfig::default()
        }
    }

    #[test]
    fn without_a_trusted_header_the_peer_is_the_client() {
        let parts = parts(Some("192.0.2.1:5000"), &["198.51.100.9"]);
        assert_eq!(
            client_ip(&parts, &AuthConfig::default()),
            "192.0.2.1".parse().ok()
        );
    }

    #[test]
    fn behind_a_proxy_the_last_hop_of_the_last_header_is_the_client() {
        let parts = parts(
            Some("10.0.0.2:5000"),
            &["203.0.113.66, 198.51.100.1", "198.51.100.9, 192.0.2.44"],
        );
        assert_eq!(
            client_ip(&parts, &behind_proxy()),
            "192.0.2.44".parse().ok()
        );
    }

    #[test]
    fn a_missing_or_garbled_forwarded_header_falls_back_to_the_peer() {
        assert_eq!(
            client_ip(&parts(Some("10.0.0.2:5000"), &[]), &behind_proxy()),
            "10.0.0.2".parse().ok()
        );
        assert_eq!(
            client_ip(
                &parts(Some("10.0.0.2:5000"), &["not-an-address"]),
                &behind_proxy()
            ),
            "10.0.0.2".parse().ok()
        );
        // A client-written first hop never wins over a garbled last one.
        assert_eq!(
            client_ip(
                &parts(Some("10.0.0.2:5000"), &["192.0.2.9, garbage"]),
                &behind_proxy()
            ),
            "10.0.0.2".parse().ok()
        );
    }

    #[test]
    fn a_request_without_connect_info_has_no_address() {
        assert_eq!(client_ip(&parts(None, &[]), &AuthConfig::default()), None);
    }

    #[test]
    fn the_session_cookie_is_found_among_others_and_in_any_cookie_header() {
        let mut headers = HeaderMap::new();
        headers.append(
            header::COOKIE,
            HeaderValue::from_static("theme=dark; okf_passkey=p1"),
        );
        headers.append(
            header::COOKIE,
            HeaderValue::from_static("okf_session=abc; x=y"),
        );
        assert_eq!(cookie(&headers, COOKIE), Some("abc"));
        assert_eq!(cookie(&headers, "okf_passkey"), Some("p1"));
        assert_eq!(cookie(&headers, "missing"), None);
        let mut empty = HeaderMap::new();
        empty.insert(header::COOKIE, HeaderValue::from_static("okf_session="));
        assert_eq!(cookie(&empty, COOKIE), None, "an empty value is no cookie");
        let mut lookalike = HeaderMap::new();
        lookalike.insert(header::COOKIE, HeaderValue::from_static("xokf_session=abc"));
        assert_eq!(cookie(&lookalike, COOKIE), None, "names match exactly");
    }

    #[test]
    fn a_set_cookie_line_carries_every_attribute() {
        let secure = set_cookie(COOKIE, "abc", Duration::from_secs(60), SameSite::Lax, true);
        assert_eq!(
            secure,
            "okf_session=abc; Max-Age=60; Path=/; HttpOnly; SameSite=Lax; Secure"
        );
        let plain = set_cookie("okf_passkey", "", Duration::ZERO, SameSite::Strict, false);
        assert_eq!(
            plain,
            "okf_passkey=; Max-Age=0; Path=/; HttpOnly; SameSite=Strict"
        );
    }

    #[test]
    fn the_csrf_header_must_equal_the_sessions_token() {
        let mut headers = HeaderMap::new();
        assert!(!csrf_matches(&headers, "token"));
        headers.insert(CSRF_HEADER, HeaderValue::from_static("other"));
        assert!(!csrf_matches(&headers, "token"));
        headers.insert(CSRF_HEADER, HeaderValue::from_static("tokenx"));
        assert!(
            !csrf_matches(&headers, "token"),
            "a longer value is no match"
        );
        headers.insert(CSRF_HEADER, HeaderValue::from_static("token"));
        assert!(csrf_matches(&headers, "token"));
    }

    #[test]
    fn only_get_head_and_options_skip_the_csrf_check() {
        for safe in [Method::GET, Method::HEAD, Method::OPTIONS] {
            assert!(is_safe_method(&safe), "{safe}");
        }
        for write in [Method::POST, Method::PUT, Method::PATCH, Method::DELETE] {
            assert!(!is_safe_method(&write), "{write}");
        }
    }

    #[test]
    fn a_console_session_never_debug_prints_its_secrets() {
        let session = ConsoleSession {
            id: "session-id-secret".to_string(),
            csrf: "csrf-token-secret".to_string(),
            expires_at: Utc::now(),
        };

        let printed = format!("{session:?}");

        assert!(!printed.contains("session-id-secret"), "{printed}");
        assert!(!printed.contains("csrf-token-secret"), "{printed}");
        assert!(printed.contains("<redacted>"), "{printed}");
    }

    #[test]
    fn account_tags_are_stable_opaque_and_distinct() {
        let alice = account_tag(Account::User("user-alice"));
        assert_eq!(alice, account_tag(Account::User("user-alice")));
        assert_ne!(alice, account_tag(Account::User("user-bob")));
        // A key named like a user's id is still another account.
        assert_ne!(alice, account_tag(Account::Key("user-alice")));
        let text = alice.to_str().expect("ascii");
        assert_eq!(text.len(), 16);
        assert!(text
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase()));
        assert!(!text.contains("alice"));
    }
}

#[cfg(test)]
mod http_tests {
    use axum::http::StatusCode;
    use chrono::Utc;

    use super::{account_tag, Account, ACCOUNT_HEADER, COOKIE};
    use crate::http::api::testing::{
        keys, login_app, user_with_password, Browser, Payload, PASSWORD,
    };
    use crate::store::audit::AuditActor;
    use crate::store::ceiling;
    use crate::store::ceiling::NewEntitlement;
    use crate::store::keys::Access;
    use crate::store::users::AdminChange;
    use crate::store::{passwords, user_sessions, users};

    #[tokio::test(flavor = "multi_thread")]
    async fn a_session_reaches_the_api_with_exactly_its_ceiling() {
        let test = login_app().await;
        user_with_password(&test, "alice", "alice@example.com", Some(PASSWORD)).await;
        crate::invalidate::testing::applied(&test.app, async {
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
        })
        .await;
        let mut browser = Browser::signed_in(&test, "alice@example.com", PASSWORD).await;

        let whoami = browser
            .send(&test, "GET", "/api/v1/whoami", Payload::Empty)
            .await;
        let session = browser
            .send(&test, "GET", "/api/v1/session", Payload::Empty)
            .await;
        let reached = browser
            .send(&test, "GET", "/api/v1/catalogs/main/tree", Payload::Empty)
            .await;
        let unreached = browser
            .send(&test, "GET", "/api/v1/catalogs/other/tree", Payload::Empty)
            .await;
        let admin_only = browser
            .send(&test, "GET", "/api/v1/users", Payload::Empty)
            .await;
        let keys_list = browser
            .send(&test, "GET", "/api/v1/keys", Payload::Empty)
            .await;

        assert_eq!(whoami.status, StatusCode::OK, "{}", whoami.text());
        let whoami = whoami.json();
        assert_eq!(whoami["kind"], "session");
        assert_eq!(whoami["key_id"], "session:alice");
        assert_eq!(whoami["name"], serde_json::Value::Null);
        assert_eq!(whoami["user"], "alice");
        assert_eq!(whoami["access"], "read");
        assert_eq!(whoami["all_catalogs"], false);
        assert_eq!(whoami["catalogs"], serde_json::json!(["main"]));
        // Issue #736: the level on each listed catalog, resolved per catalog.
        assert_eq!(whoami["levels"], serde_json::json!({ "main": "read" }));
        assert_eq!(whoami["teams"], serde_json::json!(["alice"]));
        let session = session.json();
        assert_eq!(session["user"], "alice");
        assert_eq!(session["email"], "alice@example.com");
        assert_eq!(session["admin"], false);
        // Issue #736: no ceiling (whoami's `levels` and /me/ceiling page it).
        assert!(session.get("ceiling").is_none(), "{session}");
        assert!(session["csrf"]
            .as_str()
            .is_some_and(|csrf| csrf.len() >= 43));
        assert!(session["expires_at"].is_string());
        assert_eq!(reached.status, StatusCode::OK, "{}", reached.text());
        assert_eq!(unreached.status, StatusCode::NOT_FOUND);
        assert_eq!(admin_only.status, StatusCode::FORBIDDEN);
        assert_eq!(keys_list.status, StatusCode::FORBIDDEN);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_session_writes_only_where_its_ceiling_says_write() {
        let test = login_app().await;
        user_with_password(&test, "alice", "alice@example.com", Some(PASSWORD)).await;
        let now = Utc::now();
        ceiling::entitle(
            test.app.accounts().executor(),
            &NewEntitlement {
                user: "alice",
                catalog: "main",
                access: Access::Write,
            },
            &AuditActor::cli(),
            now,
        )
        .await
        .expect("entitle main");
        ceiling::entitle(
            test.app.accounts().executor(),
            &NewEntitlement {
                user: "alice",
                catalog: "other",
                access: Access::Read,
            },
            &AuditActor::cli(),
            now,
        )
        .await
        .expect("entitle other");
        let mut browser = Browser::session_for(&test, "alice").await;
        let body = serde_json::json!({
            "disposition": "dismissed",
            "rationale": "checked",
            "idempotency_key": "k1",
        });
        let uri = |catalog: &str| {
            format!("/api/v1/catalogs/{catalog}/maintenance/findings/no-such-finding/disposition")
        };

        let on_main = browser
            .send(&test, "POST", &uri("main"), Payload::Json(body.clone()))
            .await;
        let on_other = browser
            .send(&test, "POST", &uri("other"), Payload::Json(body))
            .await;

        // Write on `main` passes the level check and reaches the lookup.
        assert_eq!(on_main.status, StatusCode::NOT_FOUND, "{}", on_main.text());
        assert_eq!(
            on_other.status,
            StatusCode::FORBIDDEN,
            "{}",
            on_other.text()
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_admin_users_session_is_an_admin_on_every_catalog() {
        let test = login_app().await;
        user_with_password(&test, "alice", "alice@example.com", Some(PASSWORD)).await;
        crate::invalidate::testing::applied(&test.app, async {
            users::set_admin(
                test.app.accounts().executor(),
                "alice",
                AdminChange {
                    on: true,
                    allow_last: false,
                },
                &AuditActor::cli(),
                Utc::now(),
            )
            .await
            .expect("set admin");
        })
        .await;
        let mut browser = Browser::signed_in(&test, "alice@example.com", PASSWORD).await;

        let whoami = browser
            .send(&test, "GET", "/api/v1/whoami", Payload::Empty)
            .await
            .json();
        let session = browser
            .send(&test, "GET", "/api/v1/session", Payload::Empty)
            .await
            .json();
        let users_list = browser
            .send(&test, "GET", "/api/v1/users", Payload::Empty)
            .await;

        assert_eq!(whoami["access"], "admin");
        assert_eq!(whoami["all_catalogs"], true);
        assert_eq!(whoami["catalogs"], serde_json::json!(["main", "other"]));
        assert_eq!(session["admin"], true);
        assert_eq!(users_list.status, StatusCode::OK, "{}", users_list.text());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_demotion_between_the_password_check_and_the_session_is_honoured() {
        // The issue #315 race: `set_admin` lands after the password was
        // checked (and its `UserAuth` read, admin) but before the session
        // exists, so `set_admin` had no session to end.
        let test = login_app().await;
        user_with_password(&test, "alice", "alice@example.com", Some(PASSWORD)).await;
        crate::invalidate::testing::applied(&test.app, async {
            users::set_admin(
                test.app.accounts().executor(),
                "alice",
                AdminChange {
                    on: true,
                    allow_last: false,
                },
                &AuditActor::cli(),
                Utc::now(),
            )
            .await
            .expect("set admin");
        })
        .await;
        let passwords::SignInOutcome::Ok(passwords::Verified { user: checked, .. }) =
            passwords::verify(
                test.app.accounts().executor(),
                "alice@example.com",
                PASSWORD,
                Utc::now(),
            )
            .await
            .expect("check the password")
        else {
            panic!("the password was refused");
        };
        assert!(checked.is_admin, "admin when the password was checked");
        crate::invalidate::testing::applied(&test.app, async {
            users::set_admin(
                test.app.accounts().executor(),
                "alice",
                AdminChange {
                    on: false,
                    allow_last: true,
                },
                &AuditActor::cli(),
                Utc::now(),
            )
            .await
            .expect("clear admin");
        })
        .await;
        let (_, session) = super::start_session(&test.app, &checked, None, "okf-test")
            .await
            .expect("start the session with the stale user");
        let mut browser = Browser::with_cookie(COOKIE, &session.id);
        browser.csrf = Some(session.csrf);

        let whoami = browser
            .send(&test, "GET", "/api/v1/whoami", Payload::Empty)
            .await
            .json();
        let current = browser
            .send(&test, "GET", "/api/v1/session", Payload::Empty)
            .await
            .json();
        let users_list = browser
            .send(&test, "GET", "/api/v1/users", Payload::Empty)
            .await;

        assert_eq!(whoami["access"], "read", "{whoami}");
        assert_eq!(whoami["all_catalogs"], false);
        assert_eq!(current["admin"], false);
        assert_eq!(users_list.status, StatusCode::FORBIDDEN);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_promotion_reaches_a_live_session_only_by_ending_it() {
        let test = login_app().await;
        user_with_password(&test, "alice", "alice@example.com", Some(PASSWORD)).await;
        let mut browser = Browser::session_for(&test, "alice").await;
        let before = browser
            .send(&test, "GET", "/api/v1/whoami", Payload::Empty)
            .await
            .json();

        users::set_admin(
            test.app.accounts().executor(),
            "alice",
            AdminChange {
                on: true,
                allow_last: false,
            },
            &AuditActor::cli(),
            Utc::now(),
        )
        .await
        .expect("set admin");
        let after = browser
            .send(&test, "GET", "/api/v1/whoami", Payload::Empty)
            .await;

        assert_eq!(before["access"], "read");
        // Decision 20: the change ended the session, at once, with no poll.
        assert_eq!(after.status, StatusCode::UNAUTHORIZED);
        assert!(after.set_cookie(COOKIE).is_none());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_cookie_write_needs_the_sessions_csrf_header() {
        let test = login_app().await;
        user_with_password(&test, "alice", "alice@example.com", Some(PASSWORD)).await;
        let mut browser = Browser::signed_in(&test, "alice@example.com", PASSWORD).await;
        let csrf = browser.csrf.take();

        let refused = browser
            .send(&test, "DELETE", "/api/v1/session", Payload::Empty)
            .await;
        browser.csrf = Some("wrong".to_string());
        let wrong = browser
            .send(&test, "DELETE", "/api/v1/session", Payload::Empty)
            .await;
        browser.csrf = csrf;
        let still_signed_in = browser
            .send(&test, "GET", "/api/v1/session", Payload::Empty)
            .await;
        let signed_out = browser
            .send(&test, "DELETE", "/api/v1/session", Payload::Empty)
            .await;
        let after = browser
            .send(&test, "GET", "/api/v1/session", Payload::Empty)
            .await;

        assert_eq!(refused.status, StatusCode::FORBIDDEN);
        assert_eq!(wrong.status, StatusCode::FORBIDDEN);
        assert_eq!(
            still_signed_in.status,
            StatusCode::OK,
            "a refused write ends nothing"
        );
        assert_eq!(signed_out.status, StatusCode::NO_CONTENT);
        assert!(signed_out
            .set_cookie(COOKIE)
            .is_some_and(|line| line.contains("Max-Age=0;")));
        assert_eq!(browser.cookie(COOKIE), None);
        assert_eq!(after.status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_bearer_key_wins_over_the_cookie() {
        let test = login_app().await;
        let keys = keys(&test).await;
        user_with_password(&test, "alice", "alice@example.com", Some(PASSWORD)).await;
        let mut browser = Browser::signed_in(&test, "alice@example.com", PASSWORD).await;
        browser.bearer = Some(keys.read.clone());

        let whoami = browser
            .send(&test, "GET", "/api/v1/whoami", Payload::Empty)
            .await
            .json();
        browser.bearer = Some("okf_not-a-real-key".to_string());
        let refused = browser
            .send(&test, "GET", "/api/v1/whoami", Payload::Empty)
            .await;

        assert_eq!(whoami["kind"], "key");
        assert_eq!(whoami["name"], "reader");
        assert_eq!(
            refused.status,
            StatusCode::UNAUTHORIZED,
            "a bad key is not rescued by the cookie"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn api_answers_name_their_account_and_refusals_do_not() {
        let test = login_app().await;
        let keys = keys(&test).await;
        let alice = user_with_password(&test, "alice", "alice@example.com", Some(PASSWORD)).await;
        let mut browser = Browser::signed_in(&test, "alice@example.com", PASSWORD).await;

        let by_session = browser
            .send(&test, "GET", "/api/v1/session", Payload::Empty)
            .await;
        let csrf = browser.csrf.take();
        let forbidden = browser
            .send(&test, "DELETE", "/api/v1/session", Payload::Empty)
            .await;
        browser.csrf = csrf;
        browser.bearer = Some(keys.read.clone());
        let by_key = browser
            .send(&test, "GET", "/api/v1/whoami", Payload::Empty)
            .await;
        browser.bearer = Some("okf_not-a-real-key".to_string());
        let refused = browser
            .send(&test, "GET", "/api/v1/whoami", Payload::Empty)
            .await;

        assert_eq!(by_session.status, StatusCode::OK);
        assert_eq!(
            by_session.headers.get(ACCOUNT_HEADER),
            Some(&account_tag(Account::User(&alice.id))),
            "a session's answer names its user"
        );
        assert_eq!(by_key.status, StatusCode::OK);
        let key_id = by_key.json()["key_id"]
            .as_str()
            .expect("whoami names its key")
            .to_string();
        assert_eq!(
            by_key.headers.get(ACCOUNT_HEADER),
            Some(&account_tag(Account::Key(&key_id))),
            "a key's answer names the key"
        );
        assert_ne!(
            by_key.headers.get(ACCOUNT_HEADER),
            by_session.headers.get(ACCOUNT_HEADER)
        );
        assert_eq!(forbidden.status, StatusCode::FORBIDDEN);
        assert_eq!(forbidden.headers.get(ACCOUNT_HEADER), None);
        assert_eq!(refused.status, StatusCode::UNAUTHORIZED);
        assert_eq!(refused.headers.get(ACCOUNT_HEADER), None);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_cookie_never_reaches_mcp_or_the_archive_routes() {
        let test = login_app().await;
        user_with_password(&test, "alice", "alice@example.com", Some(PASSWORD)).await;
        users::set_admin(
            test.app.accounts().executor(),
            "alice",
            AdminChange {
                on: true,
                allow_last: false,
            },
            &AuditActor::cli(),
            Utc::now(),
        )
        .await
        .expect("set admin");
        // An admin session: every route below would admit an admin key.
        let mut browser = Browser::session_for(&test, "alice").await;
        let initialize = serde_json::json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": {"protocolVersion": "2025-06-18", "capabilities": {},
                       "clientInfo": {"name": "t", "version": "1"}},
        });

        let alive = browser
            .send(&test, "GET", "/api/v1/whoami", Payload::Empty)
            .await;
        let mcp = browser
            .send(&test, "POST", "/mcp", Payload::Json(initialize))
            .await;
        let export = browser
            .send(&test, "GET", "/catalogs/main/export", Payload::Empty)
            .await;
        let import = browser
            .send(&test, "POST", "/catalogs/main/import", Payload::Empty)
            .await;

        assert_eq!(alive.status, StatusCode::OK, "the session itself works");
        for (route, reply) in [("mcp", mcp), ("export", export), ("import", import)] {
            assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "{route}");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_api_archive_routes_take_a_session_at_its_levels_and_with_csrf() {
        let test = login_app().await;
        user_with_password(&test, "alice", "alice@example.com", Some(PASSWORD)).await;
        ceiling::entitle(
            test.app.accounts().executor(),
            &NewEntitlement {
                user: "alice",
                catalog: "main",
                access: Access::Write,
            },
            &AuditActor::cli(),
            Utc::now(),
        )
        .await
        .expect("entitle");
        let mut writer = Browser::session_for(&test, "alice").await;

        let export = writer
            .send(&test, "GET", "/api/v1/catalogs/main/export", Payload::Empty)
            .await;
        let import = writer
            .send(
                &test,
                "POST",
                "/api/v1/catalogs/main/import",
                Payload::Empty,
            )
            .await;
        writer.csrf = None;
        let no_csrf = writer
            .send(
                &test,
                "POST",
                "/api/v1/catalogs/main/import",
                Payload::Empty,
            )
            .await;

        assert_eq!(export.status, StatusCode::OK, "{}", export.text());
        assert_eq!(&export.body[..2], &[0x1f, 0x8b], "a gzip archive");
        // Import needs `write` (issue #260): past the check, the empty body
        // is read and refused as no archive.
        assert_eq!(import.status, StatusCode::BAD_REQUEST, "{}", import.text());
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&import.body).expect("json")["error"],
            "ImportRefused"
        );
        assert_eq!(
            no_csrf.status,
            StatusCode::FORBIDDEN,
            "and a write needs CSRF"
        );
        assert!(no_csrf.text().contains("X-OKF-CSRF"), "{}", no_csrf.text());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_revoked_session_is_refused_at_once() {
        let test = login_app().await;
        let alice = user_with_password(&test, "alice", "alice@example.com", Some(PASSWORD)).await;
        let mut browser = Browser::session_for(&test, "alice").await;
        let before = browser
            .send(&test, "GET", "/api/v1/session", Payload::Empty)
            .await;

        user_sessions::revoke_all(test.app.accounts().executor(), &alice.id, None)
            .await
            .expect("revoke");
        let after = browser
            .send(&test, "GET", "/api/v1/session", Payload::Empty)
            .await;

        assert_eq!(before.status, StatusCode::OK);
        assert_eq!(after.status, StatusCode::UNAUTHORIZED, "no poll needed");
        assert!(
            after.set_cookie(COOKIE).is_none(),
            "a 401 does not clear the cookie (issue #1212)"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_idle_or_expired_session_is_refused_and_its_cookie_left_alone() {
        let test = login_app().await;
        user_with_password(&test, "alice", "alice@example.com", Some(PASSWORD)).await;
        let mut idle = Browser::signed_in(&test, "alice@example.com", PASSWORD).await;
        sqlx::query("UPDATE user_sessions SET last_seen_at = now() - interval '13 hours'")
            .execute(test.app.accounts().executor())
            .await
            .expect("age the session");

        let idle_reply = idle
            .send(&test, "GET", "/api/v1/session", Payload::Empty)
            .await;

        let mut expired = Browser::signed_in(&test, "alice@example.com", PASSWORD).await;
        sqlx::query("UPDATE user_sessions SET expires_at = now() - interval '1 second'")
            .execute(test.app.accounts().executor())
            .await
            .expect("expire the session");
        let expired_reply = expired
            .send(&test, "GET", "/api/v1/session", Payload::Empty)
            .await;

        for reply in [idle_reply, expired_reply] {
            assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
            assert!(reply.set_cookie(COOKIE).is_none());
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_unknown_cookie_is_a_401_that_leaves_it_alone() {
        let test = login_app().await;
        let mut browser = Browser::with_cookie(COOKIE, "not-a-session");

        let reply = browser
            .send(&test, "GET", "/api/v1/whoami", Payload::Empty)
            .await;
        let bare = Browser::default()
            .send(&test, "GET", "/api/v1/whoami", Payload::Empty)
            .await;

        assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
        assert!(reply.set_cookie(COOKIE).is_none());
        assert!(reply.headers.contains_key("www-authenticate"));
        assert_eq!(bare.status, StatusCode::UNAUTHORIZED);
        assert!(bare.set_cookie(COOKIE).is_none());
    }

    /// Issue #1212: a request sent with the old session's cookie, answered
    /// after the browser signed in again, must not remove the new cookie.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_late_401_for_the_old_session_leaves_the_new_sign_in_alone() {
        // Arrange: tab A holds session 1; the request in flight carries its cookie.
        let test = login_app().await;
        user_with_password(&test, "alice", "alice@example.com", Some(PASSWORD)).await;
        let mut browser = Browser::signed_in(&test, "alice@example.com", PASSWORD).await;
        let old_id = browser.cookie(COOKIE).expect("a session").to_string();
        let mut in_flight = Browser::with_cookie(COOKIE, &old_id);

        // Act: a sign-in in the same browser (another tab) ends session 1
        // and sets the new cookie; only then is the held request answered,
        // and its answer reaches the browser's jar.
        let sign_in = browser
            .send(
                &test,
                "POST",
                "/signin",
                Payload::Form(vec![
                    ("email", "alice@example.com".to_string()),
                    ("password", PASSWORD.to_string()),
                ]),
            )
            .await;
        let new_id = browser.cookie(COOKIE).expect("the new session").to_string();
        let late = in_flight
            .send(&test, "GET", "/api/v1/session", Payload::Empty)
            .await;
        browser.apply_set_cookies(&late.headers);
        let after = browser
            .send(&test, "GET", "/api/v1/session", Payload::Empty)
            .await;

        // Assert: the late answer is a 401 without a clear, and the new
        // session still authenticates.
        assert!(sign_in.status.is_redirection(), "{}", sign_in.status);
        assert_ne!(old_id, new_id, "the sign-in rotated the session");
        assert_eq!(late.status, StatusCode::UNAUTHORIZED);
        assert!(late.set_cookie(COOKIE).is_none());
        assert_eq!(browser.cookie(COOKIE), Some(new_id.as_str()));
        assert_eq!(after.status, StatusCode::OK);
        assert_eq!(after.json()["user"], "alice");
    }

    /// A browser whose session ended and that signs in nowhere reads its
    /// 401 as signed out and keeps being refused; the dead cookie opens
    /// nothing, on a read or a write.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_dead_cookie_keeps_answering_401_and_opens_nothing() {
        let test = login_app().await;
        let alice = user_with_password(&test, "alice", "alice@example.com", Some(PASSWORD)).await;
        let mut browser = Browser::session_for(&test, "alice").await;
        user_sessions::revoke_all(test.app.accounts().executor(), &alice.id, None)
            .await
            .expect("revoke");

        let read = browser
            .send(&test, "GET", "/api/v1/session", Payload::Empty)
            .await;
        let write = browser
            .send(&test, "DELETE", "/api/v1/session", Payload::Empty)
            .await;
        let again = browser
            .send(&test, "GET", "/api/v1/whoami", Payload::Empty)
            .await;

        for reply in [read, write, again] {
            assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
            assert!(reply.headers.contains_key("www-authenticate"));
        }
        assert!(browser.cookie(COOKIE).is_some(), "left in place");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn each_sign_in_gets_a_new_session_and_a_full_cookie() {
        let test = login_app().await;
        let alice = user_with_password(&test, "alice", "alice@example.com", Some(PASSWORD)).await;

        let (first_cookie, first) = super::start_session(&test.app, &alice, None, "okf-test")
            .await
            .expect("first");
        let (_, second) = super::start_session(&test.app, &alice, None, "okf-test")
            .await
            .expect("second");

        assert_ne!(first.id, second.id, "a new id at every sign-in");
        assert_ne!(first.csrf, second.csrf);
        let line = first_cookie["set-cookie"].to_str().expect("text");
        let absolute = test.app.settings().console_session_absolute.as_secs();
        assert_eq!(
            line,
            format!(
                "okf_session={}; Max-Age={absolute}; Path=/; HttpOnly; SameSite=Lax; Secure",
                first.id
            )
        );
        let stored: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM user_sessions WHERE id_hash = $1 OR csrf_token = $2",
        )
        .bind(first.id.as_bytes())
        .bind(&first.csrf)
        .fetch_one(test.app.accounts().executor())
        .await
        .expect("count");
        assert_eq!(stored, 0, "neither raw value is stored");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn signed_in_user_reads_the_cookie_outside_the_api() {
        let test = login_app().await;
        user_with_password(&test, "alice", "alice@example.com", Some(PASSWORD)).await;
        let browser = Browser::signed_in(&test, "alice@example.com", PASSWORD).await;
        let line = format!("{COOKIE}={}", browser.cookie(COOKIE).expect("a session"));
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            axum::http::header::COOKIE,
            line.parse().expect("a header value"),
        );

        let user = super::signed_in_user(&test.app, &headers)
            .await
            .expect("look up");
        let nobody = super::signed_in_user(&test.app, &axum::http::HeaderMap::new())
            .await
            .expect("look up");

        assert_eq!(user.map(|user| user.name), Some("alice".to_string()));
        assert!(nobody.is_none());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_user_is_read_from_the_database_on_first_use() {
        let test = login_app().await;
        let pool = test.app.accounts().executor();
        // Created and entitled with no poll: the user cache reads bob on
        // his first request.
        users::create(
            pool,
            &users::NewUser {
                name: "bob",
                display_name: &crate::labels::DisplayName::default(),
            },
            &AuditActor::cli(),
            Utc::now(),
        )
        .await
        .expect("create bob");
        ceiling::entitle(
            pool,
            &NewEntitlement {
                user: "bob",
                catalog: "main",
                access: Access::Write,
            },
            &AuditActor::cli(),
            Utc::now(),
        )
        .await
        .expect("entitle");
        let bob_id: String = sqlx::query_scalar("SELECT id FROM users WHERE name = 'bob'")
            .fetch_one(pool)
            .await
            .expect("bob's id");
        let principal = super::session_principal(&test.app, &bob_id)
            .await
            .expect("look up")
            .expect("bob");
        let nobody = super::session_principal(&test.app, "no-such-user")
            .await
            .expect("look up");

        assert_eq!(principal.key_id, "session:bob");
        let directory = test.app.directory();
        let main = directory.resolve("main").await.unwrap().expect("main");
        assert_eq!(principal.level_at(&main), Some(Access::Write));
        // `other` may not exist here: either way bob does not reach it.
        if let Some(other) = directory.resolve("other").await.unwrap() {
            assert_eq!(principal.level_at(&other), None);
        }
        assert!(nobody.is_none());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_key_has_no_console_session_to_read_or_end() {
        let test = login_app().await;
        let keys = keys(&test).await;
        // Field by field: `..Browser::default()` cannot fill its private `cookies`.
        let mut browser = Browser::default();
        browser.bearer = Some(keys.admin.clone());

        let read = browser
            .send(&test, "GET", "/api/v1/session", Payload::Empty)
            .await;
        let end = browser
            .send(&test, "DELETE", "/api/v1/session", Payload::Empty)
            .await;

        assert_eq!(read.status, StatusCode::FORBIDDEN);
        assert_eq!(end.status, StatusCode::FORBIDDEN);
    }
}
