//! End-to-end OAuth (spec "Testing"): discovery, consent, tokens and an MCP
//! tool call with an OAuth access token, over real HTTP with a real rmcp
//! client, beside a static key on the same server.

use crate::support;

use chrono::{TimeDelta, Utc};
use okf_mcp::config::OAuthConfig;
use okf_mcp::keys::{self, ACCESS_TOKEN_PREFIX};
use okf_mcp::store::keys::{self as key_rows, Access};
use okf_mcp::store::oauth::tokens::{self as token_rows, NewToken, TokenKind};
use support::oauth::{
    sign_in_code, start_oauth_server, start_oauth_server_with, CimdHost, OAuthClient, TokenAnswer,
};
use support::server::{call, files, structured, TestServer};

/// Never fetched: the consent POST's redirect is read, not followed.
const DCR_REDIRECT_URI: &str = "http://127.0.0.1:9/callback";

async fn server() -> TestServer {
    start_oauth_server(vec![
        ("main", files(&[("index.md", "# Main\n")])),
        ("other", files(&[("index.md", "# Other\n")])),
    ])
    .await
}

/// The catalogs a token's connection reaches, by `list_catalogs`.
async fn catalogs_of(server: &TestServer, token: &str) -> Vec<String> {
    let client = server
        .client(token, None)
        .await
        .expect("the token connects");
    let result = call(&client, "list_catalogs", serde_json::json!({})).await;
    let mut names: Vec<String> = structured(&result)["catalogs"]
        .as_array()
        .expect("catalogs")
        .iter()
        .map(|catalog| catalog["name"].as_str().expect("name").to_string())
        .collect();
    names.sort();
    names
}

/// A DCR client that has been through discovery, consent and the token
/// endpoint with a code for `access` on `catalogs`.
async fn signed_in(
    server: &TestServer,
    access: Access,
    catalogs: &[&str],
) -> (OAuthClient, TokenAnswer) {
    let client = OAuthClient::register(server, DCR_REDIRECT_URI).await;
    let resource = client.discover().await.resource;
    let code = client
        .authorize(&sign_in_code(server, access, catalogs).await, &resource)
        .await;
    let tokens = client.exchange(&code, &resource).await;
    assert_eq!(tokens.status, 200, "{}", tokens.body);
    (client, tokens)
}

/// The grant an access token acts for.
async fn grant_of(server: &TestServer, access: &str) -> String {
    let oauth = server.app.oauth().expect("OAuth is on");
    oauth
        .access
        .verify(&server.app, &oauth.settings.resource, access)
        .await
        .expect("verify")
        .expect("a principal")
        .key_id
        .clone()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cimd_client_discovers_consents_and_calls_a_tool() {
    let server = server().await;
    let host = CimdHost::start().await;
    let client = OAuthClient::new(&server, &host.client_id, &host.redirect_uri);

    let found = client.discover().await;
    assert_eq!(found.resource, format!("{}/mcp", server.base));
    assert_eq!(found.metadata["issuer"], server.base.as_str());
    assert_eq!(
        found.metadata["client_id_metadata_document_supported"],
        true
    );
    assert_eq!(
        found.metadata["code_challenge_methods_supported"][0],
        "S256"
    );
    assert_eq!(
        found.metadata["token_endpoint"],
        format!("{}/oauth/token", server.base).as_str()
    );

    let code = client
        .authorize(
            &sign_in_code(&server, Access::Read, &["main"]).await,
            &found.resource,
        )
        .await;
    let tokens = client.exchange(&code, &found.resource).await;
    assert_eq!(tokens.status, 200, "{}", tokens.body);

    assert_eq!(
        catalogs_of(&server, &tokens.access()).await,
        vec!["main".to_string()]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cimd_client_with_a_portless_loopback_redirect_uri_connects_on_its_port() {
    // Claude Code's metadata document lists `http://127.0.0.1/callback`
    // (and `http://localhost/callback`) with no port, then sends the port
    // it is listening on (RFC 8252 section 7.3).
    let server = server().await;
    let host = CimdHost::start_registering("http://127.0.0.1/callback").await;
    let client = OAuthClient::new(&server, &host.client_id, &host.redirect_uri);
    let resource = client.discover().await.resource;
    assert!(
        url::Url::parse(&host.redirect_uri)
            .expect("URL")
            .port()
            .is_some(),
        "the request names a port the document does not"
    );

    // `authorize` checks the redirect goes to `host.redirect_uri`, port
    // included; `exchange` repeats that URI exactly.
    let code = client
        .authorize(
            &sign_in_code(&server, Access::Read, &["main"]).await,
            &resource,
        )
        .await;
    let tokens = client.exchange(&code, &resource).await;
    assert_eq!(tokens.status, 200, "{}", tokens.body);
    assert_eq!(
        catalogs_of(&server, &tokens.access()).await,
        vec!["main".to_string()]
    );

    // The token request may not drop the port the code was issued for.
    let code = client
        .authorize(
            &sign_in_code(&server, Access::Read, &["main"]).await,
            &resource,
        )
        .await;
    let refused = client
        .exchange_at(&code, &resource, "http://127.0.0.1/callback")
        .await;
    assert_eq!(refused.status, 400, "{}", refused.body);
    assert_eq!(refused.body["error"], "invalid_grant");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_dcr_client_does_the_same() {
    let server = server().await;

    let (_, tokens) = signed_in(&server, Access::Write, &["main", "other"]).await;

    assert_eq!(
        catalogs_of(&server, &tokens.access()).await,
        vec!["main".to_string(), "other".to_string()]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_token_for_another_resource_is_refused() {
    let server = server().await;
    let (_, tokens) = signed_in(&server, Access::Read, &["main"]).await;
    let grant_id = grant_of(&server, &tokens.access()).await;
    // A live token of the same grant, but issued for another resource: what
    // a token stolen from another MCP server would look like here.
    let foreign = keys::generate_with(ACCESS_TOKEN_PREFIX).expect("token");
    let mut conn = server.db.pool.acquire().await.expect("connection");
    token_rows::insert(
        &mut conn,
        &NewToken {
            sha256: keys::hash(&foreign),
            grant_id: &grant_id,
            kind: TokenKind::Access,
            family_id: "foreign",
            resource: "https://other.example.com/mcp",
            expires_at: Utc::now() + TimeDelta::hours(1),
        },
        Utc::now(),
    )
    .await
    .expect("insert");
    drop(conn);

    assert!(
        server.client(&foreign, None).await.is_err(),
        "wrong audience"
    );
    assert!(
        server.client(&tokens.access(), None).await.is_ok(),
        "right audience"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn refresh_works_and_reusing_the_old_refresh_token_revokes_the_family() {
    // No reuse grace window: the replay right after the rotation is a reuse.
    let server = start_oauth_server_with(
        vec![("main", files(&[("index.md", "# Main\n")]))],
        OAuthConfig {
            refresh_reuse_grace: std::time::Duration::ZERO,
            ..OAuthConfig::default()
        },
    )
    .await;
    let (client, first) = signed_in(&server, Access::Read, &["main"]).await;
    let before = server.client(&first.access(), None).await.expect("connect");
    let first_identity = call(&before, "whoami", serde_json::json!({})).await;
    let expected: String = sqlx::query_scalar("SELECT id FROM users WHERE name = $1")
        .bind(support::server::OWNER)
        .fetch_one(&server.db.pool)
        .await
        .expect("the user's id");
    assert_eq!(structured(&first_identity)["user_id"], expected);
    let key = server
        .key("subject-key", Access::Read, &["main"], Some("main"))
        .await;
    let key_client = server.client(&key, None).await.expect("connect key");
    let key_identity = call(&key_client, "whoami", serde_json::json!({})).await;
    assert_eq!(structured(&key_identity)["user_id"], expected);
    let account: serde_json::Value = reqwest::Client::new()
        .get(format!("{}/api/v1/me", server.base))
        .bearer_auth(&key)
        .send()
        .await
        .expect("account request")
        .error_for_status()
        .expect("account response")
        .json()
        .await
        .expect("account JSON");
    assert_eq!(account["user_id"], expected);
    assert_eq!(account["user"], support::server::OWNER);

    let second = client.refresh(&first.refresh()).await;
    assert_eq!(second.status, 200, "{}", second.body);
    let after = server
        .client(&second.access(), None)
        .await
        .expect("connect");
    let second_identity = call(&after, "whoami", serde_json::json!({})).await;
    assert_eq!(structured(&second_identity)["user_id"], expected);
    assert_eq!(
        catalogs_of(&server, &second.access()).await,
        vec!["main".to_string()]
    );

    let replay = client.refresh(&first.refresh()).await;
    assert_eq!(replay.status, 400);
    assert_eq!(replay.body["error"], "invalid_grant");
    assert!(
        server.client(&second.access(), None).await.is_err(),
        "family revoked"
    );
    assert!(
        server.client(&first.access(), None).await.is_err(),
        "the first one too"
    );
    assert_eq!(client.refresh(&second.refresh()).await.status, 400);
}

/// Issue #884: two processes of one client refresh with the same token at
/// once. Within the default grace window both get a working pair, and the
/// connection survives.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_racing_refresh_within_the_grace_window_keeps_the_connection() {
    let server = server().await;
    let (client, first) = signed_in(&server, Access::Read, &["main"]).await;

    // `join!` borrows its futures' arguments, so the token gets a binding
    // that outlives them (a temporary would be dropped too soon).
    let shared = first.refresh();
    let (won, lost) = tokio::join!(client.refresh(&shared), client.refresh(&shared));

    assert_eq!(won.status, 200, "{}", won.body);
    assert_eq!(lost.status, 200, "{}", lost.body);
    for pair in [&won, &lost] {
        assert_eq!(
            catalogs_of(&server, &pair.access()).await,
            vec!["main".to_string()]
        );
        assert_eq!(client.refresh(&pair.refresh()).await.status, 200);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_static_key_still_works_and_its_401_names_the_metadata() {
    let server = server().await;
    let key = server
        .key("example-key", Access::Read, &["main"], Some("main"))
        .await;

    assert_eq!(catalogs_of(&server, &key).await, vec!["main".to_string()]);
    let refused = reqwest::Client::new()
        .post(server.mcp_url())
        .bearer_auth("okf_not-a-key")
        .send()
        .await
        .expect("POST /mcp");
    assert_eq!(refused.status(), 401);
    assert_eq!(
        refused.headers()["www-authenticate"],
        format!(
            "Bearer resource_metadata=\"{}/.well-known/oauth-protected-resource\"",
            server.base
        )
        .as_str()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_revoked_grant_stops_its_tokens_at_the_next_poll() {
    let server = server().await;
    let (client, tokens) = signed_in(&server, Access::Read, &["main"]).await;
    let grant_id = grant_of(&server, &tokens.access()).await;

    crate::support::server::applied(&server.app, async {
        key_rows::revoke_by_id(
            &server.db.pool,
            &grant_id,
            &okf_mcp::store::audit::AuditActor::cli(),
            Utc::now(),
        )
        .await
        .expect("revoke");
    })
    .await;

    assert!(server.client(&tokens.access(), None).await.is_err());
    assert_eq!(client.refresh(&tokens.refresh()).await.status, 400);
}

/// A user's edit of their grant's catalogs (issue #267) reaches the tokens
/// the grant already holds: the same access token, on its next request,
/// sees the narrower reach, with no new sign-in. A widening of a grant from
/// an admin's code is refused and changes nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_edit_of_a_grants_catalogs_reaches_its_live_token_on_the_next_request() {
    use okf_mcp::store::audit::AuditActor;
    use okf_mcp::store::oauth::grant_edit::set_own_catalogs;
    use std::collections::BTreeMap;

    let server = server().await;
    let (_client, tokens) = signed_in(&server, Access::Write, &["main", "other"]).await;
    let access = tokens.access();
    let grant_id = grant_of(&server, &access).await;
    let owner: String = sqlx::query_scalar("SELECT user_id FROM api_keys WHERE id = $1")
        .bind(&grant_id)
        .fetch_one(&server.db.pool)
        .await
        .expect("the grant's owner");
    assert_eq!(catalogs_of(&server, &access).await, ["main", "other"]);
    let edit = |wanted: &[(&str, Access)]| {
        let wanted: BTreeMap<String, Access> = wanted
            .iter()
            .map(|(catalog, level)| (catalog.to_string(), *level))
            .collect();
        let (pool, owner, grant_id) = (&server.db.pool, &owner, &grant_id);
        async move {
            set_own_catalogs(
                pool,
                grant_id,
                owner,
                &wanted,
                &AuditActor::cli(),
                Utc::now(),
            )
            .await
        }
    };

    let narrowed =
        crate::support::server::applied(&server.app, edit(&[("main", Access::Read)])).await;
    assert!(narrowed.expect("narrow the grant"));
    assert_eq!(
        catalogs_of(&server, &access).await,
        ["main"],
        "the same token sees the edit on its next request"
    );

    // Adding the catalog back is a widening of an admin-minted grant.
    let widened = crate::support::server::applied(
        &server.app,
        edit(&[("main", Access::Read), ("other", Access::Read)]),
    )
    .await;
    assert!(
        matches!(widened, Err(okf_mcp::error::OkfError::Refused { .. })),
        "{widened:?}"
    );
    assert_eq!(catalogs_of(&server, &access).await, ["main"]);
}

/// A publish through a self-issued OAuth grant records the grant owner's
/// user on the revision (issue #1055; the bug #986 fixed was every Claude Code
/// edit going out unattributed).
///
/// The test server runs no housekeeping, so the `user_id` read right after
/// the publish was written by the publish itself, not by the
/// `backfill_revision_users` job (issue #1054).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_publish_through_an_oauth_grant_records_the_grants_user() {
    let server = server().await;
    let (_client, tokens) = signed_in(&server, Access::Write, &["main"]).await;
    let mcp = server
        .client(&tokens.access(), None)
        .await
        .expect("the grant's token connects");
    let owner_id: String = sqlx::query_scalar("SELECT id FROM users WHERE name = $1")
        .bind(support::server::OWNER)
        .fetch_one(&server.db.pool)
        .await
        .expect("the grant's user exists");

    let handle = support::server::open_changeset(&mcp, Some("main")).await;
    structured(
        &call(
            &mcp,
            "edit_document",
            serde_json::json!({"catalog": "main", "changeset": handle, "path": "/index.md",
                   "old_str": "# Main\n", "new_str": "# Main\n\nEdited by a grant.\n"}),
        )
        .await,
    );
    let published = call(
        &mcp,
        "publish",
        serde_json::json!({"catalog": "main", "changeset": handle, "message": "by grant"}),
    )
    .await;
    assert_eq!(structured(&published)["published"], true, "{published:?}");
    let shown = call(
        &mcp,
        "history",
        serde_json::json!({"catalog": "main", "path": "/index.md"}),
    )
    .await;

    let stored: Option<String> = sqlx::query_scalar(
        "SELECT user_id FROM catalog.revisions WHERE path = 'index.md' AND message = 'by grant'",
    )
    .fetch_one(&server.db.store())
    .await
    .expect("the published revision exists");
    assert_eq!(stored.as_deref(), Some(owner_id.as_str()));
    let newest = &structured(&shown)["revisions"][0];
    assert_eq!(newest["message"], "by grant", "{newest}");
    assert_eq!(newest["actor"], "example-actor", "{newest}");
    assert_eq!(newest["user"], support::server::OWNER, "{newest}");
    assert!(newest["user_label"].is_string(), "{newest}");
}
