//! The open-route guard (issue #890): which routes take no bearer key, and a
//! test that fails when one appears that nobody decided on.
//!
//! axum has no public listing of a router's routes, so the guard works from
//! two sides and says plainly what each one covers:
//!
//! 1. **A source scan** reads the non-test code of `src/http` and
//!    `src/oauth` for every path literal passed to `.route(`,
//!    `.route_service(`, `.nest(` or `.nest_service(` (a named `const` path
//!    is looked up). Each path must be in [`ROOT_ROUTES`] or be an
//!    `/api/v1` route (any path registered under `src/http/api/`). A new
//!    registration that nobody listed fails the test and names the file
//!    and path.
//! 2. **A probe** sends each listed route, and each `/api/v1` route the
//!    scan found, a request with no credentials to the real [`router`] and
//!    checks the answer against the route's entry: a keyed or `/api/v1`
//!    route must answer 401 to every method, `HEAD`, `OPTIONS`, `TRACE` and
//!    `CONNECT` included (the gate wraps a route's 405 as well); an open route must never answer with the credential gate's 401 (a
//!    sign-in form's own 401 for a bad password is not one), and
//!    one that needs a feature answers 404 while the feature is off.
//!    It runs against three routers: OAuth, passkeys and sign-in off (no
//!    `public_url`), those on (`public_url`), and OIDC on as well.
//!
//! What this does not catch: a route registered outside `src/http` and
//! `src/oauth`, a path built at run time rather than named by a literal or
//! a `const`, and a route registered in a `#[cfg(test)]` item or in a file
//! named `*_tests.rs` or `testing.rs` (those are skipped; code after a test
//! module is scanned, by cutting each `#[cfg(test)]` item out by its braces),
//! and a wildcard route is not checked to be served. A probe alone could not
//! find a route nobody listed; the scan is what does, and it is only as wide
//! as those directories.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use regex::Regex;
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;

use crate::config::{AuthConfig, Config};
use crate::http::api::testing::{login_config, MAIN};
use crate::http::router;
use crate::mcp::testing::{app_with, TestApp};
use crate::oidc::testing::{self as idp, SECRET};

/// Who may call a route without a credential.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Access {
    /// Behind `require_key`: a bearer key, nothing else.
    Keyed,
    /// Behind `require_principal`, under `/api/v1`: a key or a console
    /// session cookie.
    Principal,
    /// Open by design: no credential is possible or needed.
    Open,
    /// A router mount (`.nest`), probed through the routes under it.
    Mount,
}

/// What a route needs before it is mounted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Needs {
    /// Always mounted.
    Always,
    /// Mounted when `public_url` is set (OAuth, passkeys, sign-in links).
    PublicUrl,
    /// Mounted when an `[[auth.oidc]]` provider is configured.
    Oidc,
    /// Mounted when `[attachments]` is enabled. No probed setup enables it,
    /// so the route must answer as an unknown path (`attachments_tests.rs`
    /// probes it with attachments on).
    Attachments,
}

/// One route outside the `/api/v1` files, with its decision.
struct RootRoute {
    path: &'static str,
    access: Access,
    needs: Needs,
}

const fn route(path: &'static str, access: Access, needs: Needs) -> RootRoute {
    RootRoute {
        path,
        access,
        needs,
    }
}

/// Every route registered outside `src/http/api/`, and whether it is open.
/// Adding a route to the server means adding it here, with a reason to be
/// `Open` (the docs name them: "OAuth connectors", "Signing in", "The web
/// console").
const ROOT_ROUTES: &[RootRoute] = &[
    // Keyed: a bearer key.
    route("/mcp", Access::Keyed, Needs::Always),
    route("/catalogs/{name}/export", Access::Keyed, Needs::Always),
    route("/catalogs/{name}/import", Access::Keyed, Needs::Always),
    // The one route open on every deployment.
    route("/healthz", Access::Open, Needs::Always),
    // The web console and the reader: static files and pages; the data
    // behind them is `/api/v1`.
    route("/", Access::Open, Needs::Always),
    route("/ui", Access::Open, Needs::Always),
    route("/ui/", Access::Open, Needs::Always),
    route("/ui/manifest.json", Access::Open, Needs::Always),
    route("/ui/{*path}", Access::Open, Needs::Always),
    route("/ui/brand.json", Access::Open, Needs::Always),
    route("/read", Access::Open, Needs::Always),
    route("/read/", Access::Open, Needs::Always),
    route("/read/shell.json", Access::Open, Needs::Always),
    route("/read/sw.js", Access::Open, Needs::Always),
    route("/read/{*path}", Access::Open, Needs::Always),
    // Signing in: the sign-in page is always there; the forgot, setup and
    // reset pages need `public_url`.
    route("/signin", Access::Open, Needs::Always),
    route("/signin/forgot", Access::Open, Needs::PublicUrl),
    route("/account/setup", Access::Open, Needs::PublicUrl),
    route("/account/reset", Access::Open, Needs::PublicUrl),
    // OAuth: a client has no key until the flow gives it one.
    route("/oauth/register", Access::Open, Needs::PublicUrl),
    route("/oauth/authorize", Access::Open, Needs::PublicUrl),
    route("/oauth/token", Access::Open, Needs::PublicUrl),
    route("/oauth/revoke", Access::Open, Needs::PublicUrl),
    route(
        "/.well-known/oauth-protected-resource",
        Access::Open,
        Needs::PublicUrl,
    ),
    route(
        "/.well-known/oauth-protected-resource/mcp",
        Access::Open,
        Needs::PublicUrl,
    ),
    route(
        "/.well-known/oauth-authorization-server",
        Access::Open,
        Needs::PublicUrl,
    ),
    // Passkey sign-in and first-time setup: the user has no session yet.
    route("/auth/passkey/setup/start", Access::Open, Needs::PublicUrl),
    route("/auth/passkey/setup/finish", Access::Open, Needs::PublicUrl),
    route("/auth/passkey/signin/start", Access::Open, Needs::PublicUrl),
    route(
        "/auth/passkey/signin/finish",
        Access::Open,
        Needs::PublicUrl,
    ),
    // The upload and download tokens in the path are the credential (plan
    // Tasks 8 and 10).
    route(
        "/attachments/upload/{token}",
        Access::Open,
        Needs::Attachments,
    ),
    route(
        "/attachments/download/{token}",
        Access::Open,
        Needs::Attachments,
    ),
    // OIDC sign-in: the browser is sent away and back.
    route("/auth/oidc/{provider}/start", Access::Open, Needs::Oidc),
    route("/auth/oidc/{provider}/callback", Access::Open, Needs::Oidc),
    // The API: mounted once, gated inside (`api::routes`).
    route("/api/v1", Access::Mount, Needs::Always),
    // Registered outside `src/http/api/` but nested under `/api/v1`, so
    // behind `require_principal` like the rest.
    route(
        "/me/passkeys/register/start",
        Access::Principal,
        Needs::Always,
    ),
    route(
        "/me/passkeys/register/finish",
        Access::Principal,
        Needs::Always,
    ),
    route(
        "/me/passkeys/confirm/start",
        Access::Principal,
        Needs::Always,
    ),
    route(
        "/me/identities/{provider}/link",
        Access::Principal,
        Needs::Always,
    ),
    route(
        "/me/identities/{provider}/reauth",
        Access::Principal,
        Needs::Always,
    ),
];

/// Which of the three routers is being probed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Setup {
    /// No `public_url`: OAuth, passkeys and the emailed-link pages are off.
    Off,
    /// `public_url` set.
    PublicUrl,
    /// `public_url` set and one OIDC provider.
    Oidc,
}

impl Setup {
    /// Whether a route that needs `needs` is mounted here.
    fn mounts(self, needs: Needs) -> bool {
        match needs {
            Needs::Always => true,
            Needs::PublicUrl => self != Setup::Off,
            Needs::Oidc => self == Setup::Oidc,
            Needs::Attachments => false,
        }
    }
}

/// A route found in the source.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Found {
    /// The path as written, with `{param}` and `{*rest}` segments.
    path: String,
    /// Where it was found, `src/http/foo.rs`.
    file: String,
    /// Whether the file is under `src/http/api/`.
    in_api: bool,
}

/// Every `.rs` file under `dir`, test-only files left out.
fn source_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).expect("read a source directory") {
        let path = entry.expect("a directory entry").path();
        if path.is_dir() {
            source_files(&path, out);
            continue;
        }
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        let test_only = name.ends_with("_tests.rs") || name == "testing.rs";
        if name.ends_with(".rs") && !test_only {
            out.push(path);
        }
    }
}

/// A copy of `text` with the inside of every comment, string literal and
/// char literal blanked to spaces (newlines kept), so a brace or an attribute
/// written in one is not mistaken for code. The copy is as long as `text`,
/// byte for byte, so an offset found in it is an offset in `text`.
fn mask_non_code(text: &str) -> Vec<u8> {
    let bytes = text.as_bytes();
    let mut masked = bytes.to_vec();
    let blank = |masked: &mut Vec<u8>, from: usize, to: usize| {
        for byte in &mut masked[from..to.min(bytes.len())] {
            if *byte != b'\n' {
                *byte = b' ';
            }
        }
    };
    let is_ident = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'_';
    let mut i = 0;
    while i < bytes.len() {
        let rest = &bytes[i..];
        if rest.starts_with(b"//") {
            let end = rest
                .iter()
                .position(|&b| b == b'\n')
                .map_or(bytes.len(), |n| i + n);
            blank(&mut masked, i, end);
            i = end;
        } else if rest.starts_with(b"/*") {
            // Block comments nest in Rust.
            let (mut depth, mut j) = (1, i + 2);
            while j < bytes.len() && depth > 0 {
                if bytes[j..].starts_with(b"/*") {
                    depth += 1;
                    j += 2;
                } else if bytes[j..].starts_with(b"*/") {
                    depth -= 1;
                    j += 2;
                } else {
                    j += 1;
                }
            }
            blank(&mut masked, i, j);
            i = j;
        } else if rest[0] == b'"' {
            let mut j = i + 1;
            while j < bytes.len() && bytes[j] != b'"' {
                j += if bytes[j] == b'\\' { 2 } else { 1 };
            }
            blank(&mut masked, i, j + 1);
            i = j + 1;
        } else if rest[0] == b'r' && (i == 0 || !is_ident(bytes[i - 1]) || bytes[i - 1] == b'b') {
            // A raw string `r"..."` or `r#"..."#` (a `b` before it is fine);
            // otherwise an identifier starting with `r`.
            let hashes = rest[1..].iter().take_while(|&&b| b == b'#').count();
            if rest.get(1 + hashes) == Some(&b'"') {
                let closer = [&b"\""[..], &vec![b'#'; hashes]].concat();
                let body = i + 2 + hashes;
                let end = bytes[body..]
                    .windows(closer.len())
                    .position(|w| w == closer.as_slice())
                    .map_or(bytes.len(), |n| body + n + closer.len());
                blank(&mut masked, i, end);
                i = end;
            } else {
                i += 1;
            }
        } else if rest[0] == b'\'' {
            // A char literal (`'x'`, `'\n'`, `'{'`) or a lifetime (`'a`).
            let mut chars = text[i + 1..].chars();
            let first = chars.next();
            let end = match first {
                Some('\\') => bytes[i + 2..]
                    .iter()
                    .position(|&b| b == b'\'')
                    .map(|n| i + 2 + n + 1),
                Some(c) if chars.next() == Some('\'') => Some(i + 1 + c.len_utf8() + 1),
                _ => None,
            };
            match end {
                Some(end) => {
                    blank(&mut masked, i, end);
                    i = end;
                }
                None => i += 1,
            }
        } else {
            i += 1;
        }
    }
    masked
}

/// The file's production code: `text` with every `#[cfg(test)]` item cut out,
/// wherever it stands (issue #1296). An item runs from its attribute to the
/// `}` that closes its first `{` (a `mod`, `fn` or `impl`), or to its `;` (a
/// `use` or a `mod x;`), found on a copy with comments, strings and chars
/// blanked, so a brace in one cannot end the item early. Code after a test
/// module is kept, so a route registered there is still scanned. Only the
/// plain `#[cfg(test)]` form is cut; `#[cfg(all(test, ..))]` is not.
fn non_test_text(text: &str) -> String {
    let masked = mask_non_code(text);
    let masked_str = String::from_utf8_lossy(&masked).into_owned();
    let attribute = Regex::new(r"#\[cfg\(test\)\]").expect("a valid pattern");
    let mut kept = String::with_capacity(text.len());
    let mut copied_to = 0;
    for found in attribute.find_iter(&masked_str) {
        if found.start() < copied_to {
            continue; // inside an item already cut
        }
        let mut depth = 0usize;
        let mut end = masked.len();
        let mut in_use = false;
        let item = masked_str[found.end()..].trim_start();
        if item.starts_with("use ") || item.starts_with("pub use ") {
            in_use = true;
        }
        for (offset, &byte) in masked[found.end()..].iter().enumerate() {
            match byte {
                b'{' => depth += 1,
                b'}' => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 && !in_use {
                        end = found.end() + offset + 1;
                        break;
                    }
                }
                b';' if depth == 0 => {
                    end = found.end() + offset + 1;
                    break;
                }
                _ => {}
            }
        }
        kept.push_str(&text[copied_to..found.start()]);
        copied_to = end;
    }
    kept.push_str(&text[copied_to..]);
    kept
}

/// The `const NAME: &str = "..."` values anywhere under `src/`.
fn path_consts() -> std::collections::BTreeMap<String, String> {
    let pattern = Regex::new(r#"const (\w+): &str =\s*"([^"]*)";"#).expect("a valid pattern");
    let mut files = Vec::new();
    source_files(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
        &mut files,
    );
    let mut consts = std::collections::BTreeMap::new();
    for file in files {
        let text = std::fs::read_to_string(&file).expect("read a source file");
        for found in pattern.captures_iter(&text) {
            consts.insert(found[1].to_string(), found[2].to_string());
        }
    }
    consts
}

/// Every route path registered in the non-test code of `src/http` and
/// `src/oauth`.
fn scan_registered_routes() -> BTreeSet<Found> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    // A literal path, a bare `const` name, a `.fallback*(` call, or anything
    // else after the parenthesis (captured so it fails loudly below).
    let registration = Regex::new(
        r#"\.(route|route_service|nest|nest_service|fallback|fallback_service)\(\s*(?:"([^"]*)"|([A-Za-z_][A-Za-z0-9_]*)\s*[,)]|([^\s]))"#,
    )
    .expect("a valid pattern");
    let consts = path_consts();
    let mut files = Vec::new();
    source_files(&root.join("src/http"), &mut files);
    source_files(&root.join("src/oauth"), &mut files);
    let mut found = BTreeSet::new();
    for file in files {
        let text = std::fs::read_to_string(&file).expect("read a source file");
        let relative = file
            .strip_prefix(root)
            .expect("under the manifest directory")
            .to_string_lossy()
            .into_owned();
        for capture in registration.captures_iter(&non_test_text(&text)) {
            let method = &capture[1];
            let path = if method.starts_with("fallback") {
                // A catch-all has no path; any outside `src/http/api/` is
                // reported by name, since an open one would answer every
                // unknown URL.
                FALLBACK.to_string()
            } else {
                match (capture.get(2), capture.get(3)) {
                    (Some(literal), _) => literal.as_str().to_string(),
                    (None, Some(name)) => consts.get(name.as_str()).cloned().unwrap_or_else(|| {
                        panic!(
                            "{relative}: `.{method}(` names its path with `{}`, which is not \
                                 a `const` the open-route guard can read; give it a literal path",
                            name.as_str()
                        )
                    }),
                    (None, None) => panic!(
                        "{relative}: `.{method}(` takes a path that is neither a literal nor a \
                         `const` name (it starts with `{}`); the open-route guard cannot read it",
                        &capture[4]
                    ),
                }
            };
            found.insert(Found {
                path,
                in_api: relative.starts_with("src/http/api/"),
                file: relative.clone(),
            });
        }
    }
    found
}

/// A concrete URL for a route template: `{provider}` becomes the configured
/// OIDC provider's id, every other `{param}` and `{*rest}` a value.
fn concrete(path: &str) -> String {
    let segments = Regex::new(r"\{\*?\w+\}").expect("a valid pattern");
    segments
        .replace_all(path, |found: &regex::Captures| {
            if &found[0] == "{provider}" {
                "example"
            } else {
                "x"
            }
        })
        .into_owned()
}

/// The path recorded for a `.fallback(` registration.
const FALLBACK: &str = "<fallback>";

/// The methods tried on a route.
const METHODS: [&str; 9] = [
    "GET", "POST", "PUT", "PATCH", "DELETE", "HEAD", "OPTIONS", "TRACE", "CONNECT",
];

/// An answer to a request with no credentials.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Answer {
    status: StatusCode,
    /// Whether it is the credential gate's refusal: a 401 with a
    /// `WWW-Authenticate: Bearer` challenge (`require_key` and
    /// `require_principal`). The sign-in form's own 401 for a bad password
    /// has no challenge, so it is not one.
    gate_refusal: bool,
}

/// Sends `method uri` with no credentials.
async fn probe(router: &Router, method: &str, uri: &str) -> Answer {
    let request = Request::builder()
        .method(method)
        .uri(uri)
        .body(Body::empty())
        .expect("a valid request");
    let response = router
        .clone()
        .oneshot(request)
        .await
        .expect("the router answers");
    let status = response.status();
    let gate_refusal = status == StatusCode::UNAUTHORIZED
        && response
            .headers()
            .get("www-authenticate")
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.starts_with("Bearer"));
    Answer {
        status,
        gate_refusal,
    }
}

/// Every method's status for `uri`.
async fn probe_all(router: &Router, uri: &str) -> Vec<(&'static str, Answer)> {
    let mut answers = Vec::with_capacity(METHODS.len());
    for method in METHODS {
        answers.push((method, probe(router, method, uri).await));
    }
    answers
}

/// A route that needs a credential: every method, the unusual ones included
/// (`HEAD`, `OPTIONS`, `TRACE`, `CONNECT`), is refused by the credential
/// gate. There is no allowance for a 405: `route_layer` wraps a route's
/// method-not-allowed answer too, so a gated path answers 401 to every
/// method, and any other answer names the method that got past the gate.
fn expect_refused(failures: &mut Vec<String>, label: &str, uri: &str, answers: &[(&str, Answer)]) {
    let open: Vec<String> = answers
        .iter()
        .filter(|(_, a)| !a.gate_refusal)
        .map(|(method, a)| format!("{method} answered {}", a.status))
        .collect();
    if !open.is_empty() {
        failures.push(format!(
            "{label}: {uri} is not behind the credential check for every method: {}",
            open.join(", ")
        ));
    }
}

async fn check_router(setup: Setup, test: &TestApp, scanned: &BTreeSet<Found>) -> Vec<String> {
    let router = router(std::sync::Arc::clone(&test.app), &CancellationToken::new());
    let label = format!("{setup:?}");
    let mut failures = Vec::new();

    // Every route in the table.
    for entry in ROOT_ROUTES {
        let uri = concrete(entry.path);
        let mounted = setup.mounts(entry.needs);
        match entry.access {
            Access::Mount => {}
            Access::Keyed => {
                let answers = probe_all(&router, &uri).await;
                expect_refused(&mut failures, &label, &uri, &answers);
            }
            Access::Principal => {
                let uri = format!("/api/v1{uri}");
                let answers = probe_all(&router, &uri).await;
                expect_refused(&mut failures, &label, &uri, &answers);
            }
            Access::Open => {
                let answers = probe_all(&router, &uri).await;
                if answers.iter().any(|(_, a)| a.gate_refusal) {
                    failures.push(format!(
                        "{label}: {uri} is listed as open but is behind the credential check: {answers:?}"
                    ));
                }
                let exists = answers.iter().any(|(_, a)| {
                    a.status != StatusCode::NOT_FOUND && a.status != StatusCode::METHOD_NOT_ALLOWED
                });
                // A wildcard route answers 404 for a file that is not
                // there, so only a named path proves it is mounted.
                let checkable = !entry.path.contains("{*");
                if mounted && checkable && !exists {
                    failures.push(format!(
                        "{label}: {uri} is listed but not served: {answers:?}"
                    ));
                }
                if !mounted && exists {
                    failures.push(format!(
                        "{label}: {uri} is served although {:?} is off: {answers:?}",
                        entry.needs
                    ));
                }
            }
        }
    }

    // Every `/api/v1` route the scan found.
    for found in scanned
        .iter()
        .filter(|found| found.in_api && found.path != FALLBACK)
    {
        let uri = format!("/api/v1{}", concrete(&found.path));
        let answers = probe_all(&router, &uri).await;
        expect_refused(&mut failures, &label, &uri, &answers);
    }
    failures
}

/// Settings with one OIDC provider; the secret is in a variable only this
/// test uses.
fn oidc_config(provider: &idp::MockIdp) -> Config {
    const SECRET_ENV: &str = "OKF_TEST_OIDC_SECRET_OPEN_ROUTES";
    std::env::set_var(SECRET_ENV, SECRET);
    Config {
        auth: AuthConfig {
            oidc: vec![idp::provider(provider, SECRET_ENV)],
            ..AuthConfig::default()
        },
        ..login_config()
    }
}

/// Every route registered in the source is in the table (or is an
/// `/api/v1` route), and every table entry is still registered.
#[test]
fn every_registered_route_is_listed() {
    let scanned = scan_registered_routes();
    let known: BTreeSet<&str> = ROOT_ROUTES.iter().map(|entry| entry.path).collect();
    let mut problems = Vec::new();

    for found in scanned.iter().filter(|found| !found.in_api) {
        if !known.contains(found.path.as_str()) {
            problems.push(format!(
                "{} registers `{}`, which is not in the open-route inventory \
                 (src/http/open_routes_tests.rs): decide whether it needs a credential \
                 and list it",
                found.file, found.path
            ));
        }
    }
    let registered: BTreeSet<&str> = scanned
        .iter()
        .filter(|found| !found.in_api)
        .map(|found| found.path.as_str())
        .collect();
    for entry in ROOT_ROUTES {
        if !registered.contains(entry.path) {
            problems.push(format!(
                "`{}` is in the open-route inventory but no longer registered in src/http or src/oauth",
                entry.path
            ));
        }
    }

    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

/// Every route answers as its entry says with no credentials, with OAuth
/// off, with it on, and with OIDC on too.
#[tokio::test(flavor = "multi_thread")]
async fn only_the_listed_routes_are_open() {
    let scanned = scan_registered_routes();
    let files: &[(&str, &[(&str, &str)])] = &[("main", MAIN)];
    let provider = idp::start().await;
    let mut failures = Vec::new();

    for (setup, config) in [
        (Setup::Off, Config::default()),
        (Setup::PublicUrl, login_config()),
        (Setup::Oidc, oidc_config(&provider)),
    ] {
        let test = app_with(files, config).await;
        failures.extend(check_router(setup, &test, &scanned).await);
    }

    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// A route registered in production code after a test module is kept, and
/// the test module's own routes are cut (issue #1296).
#[test]
fn production_code_after_a_test_module_is_scanned() {
    let text = "fn a() { r.route(\"/before\", x); }\n\
        #[cfg(test)]\n\
        mod tests {\n    fn t() { r.route(\"/in-test\", x); }\n}\n\
        fn b() { r.route(\"/after\", x); }\n";
    let kept = non_test_text(text);
    assert!(kept.contains("/before"));
    assert!(
        kept.contains("/after"),
        "code after the test module is lost"
    );
    assert!(!kept.contains("/in-test"));
}

/// Braces in strings, raw strings, chars, lifetimes and comments inside a
/// test module do not end it early, and several test items are all cut.
#[test]
fn braces_in_literals_and_comments_do_not_end_a_test_item() {
    let text = concat!(
        "#[cfg(test)]\nuse std::{fmt, io};\n",
        "#[cfg(test)]\nmod tests {\n",
        "    // a stray } in a comment\n    /* and { here /* nested } */ } */\n",
        "    const S: &str = \"}}\\\"}\";\n    const R: &str = r#\"} \" }\"#;\n",
        "    const C: char = '}'; const E: char = '\\''; fn f<'a>(x: &'a str) {}\n",
        "    fn t() { r.route(\"/in-test\", x); }\n}\n",
        "#[cfg(test)]\nfn helper() { r.route(\"/helper\", x); }\n",
        "fn prod() { r.route(\"/prod\", x); }\n",
    );
    let kept = non_test_text(text);
    assert!(kept.contains("/prod"), "kept: {kept}");
    assert!(!kept.contains("/in-test"), "kept: {kept}");
    assert!(!kept.contains("/helper"), "kept: {kept}");
    assert!(!kept.contains("fmt"), "kept: {kept}");
}

/// A `#[cfg(test)]` written inside a string or comment cuts nothing.
#[test]
fn a_cfg_test_in_a_string_or_comment_is_not_an_item() {
    let text =
        "// #[cfg(test)]\nconst A: &str = \"#[cfg(test)]\";\nfn p() { r.route(\"/p\", x); }\n";
    assert_eq!(non_test_text(text), text);
}
