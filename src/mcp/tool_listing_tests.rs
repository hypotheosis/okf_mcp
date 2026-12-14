//! Issue #1666: `tools/list` hides the runner-only maintenance tools from every
//! credential without the reporting flag, and shows the maintenance runner's
//! key every tool its contract needs. Hiding is not authorization: a call to
//! a hidden tool is refused as before.

use std::sync::Arc;

use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use super::*;
use crate::auth::{CredentialKind, Principal};
use crate::config::Config;
use crate::investigator::contract::ALLOWED;
use crate::mcp::maintenance::RUNNER_ONLY;
use crate::mcp::testing::{app_with, principal_with_reporting, stored_secret, McpProbe};
use crate::store::keys::Access;

/// The maintenance tools every credential sees.
const REVIEW_TOOLS: [&str; 6] = [
    "maintenance_close",
    "maintenance_dispose",
    "maintenance_get_finding",
    "maintenance_get_run",
    "maintenance_list_findings",
    "maintenance_list_runs",
];

/// The names `server` lists `principal`.
fn names(server: &OkfServer, principal: Option<&Principal>) -> Vec<String> {
    server
        .listed_tools(principal)
        .iter()
        .map(|tool| tool.name.to_string())
        .collect()
}

/// Checks `listed` hides exactly the runner-only tools and keeps the rest.
fn assert_hides_runner_tools(kind: &str, listed: &[String]) {
    for tool in RUNNER_ONLY {
        assert!(
            !listed.iter().any(|name| name == tool),
            "{kind} sees {tool}"
        );
    }
    for tool in REVIEW_TOOLS {
        assert!(
            listed.iter().any(|name| name == tool),
            "{kind} lacks {tool}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn every_principal_kind_is_listed_by_the_reporting_flag_alone() {
    let test = app_with(&[("pg", &[])], Config::default()).await;
    let server = OkfServer::new(Arc::clone(&test.app));
    // The runner's key sees every tool this server registered (its config
    // drops some from `OkfServer::tools()`), which is the baseline.
    let runner = principal_with_reporting("runner", Access::Read, &["pg"], None, true);
    let all = names(&server, Some(&runner)).len();
    assert!(all > RUNNER_ONLY.len());

    // An ordinary key, at each level, an operator-style admin key, an OAuth
    // grant and a console session: none has the flag, none sees the four.
    let with_kind = |kind: CredentialKind| {
        let mut principal = principal_with_reporting("k", Access::Write, &["pg"], None, false);
        Arc::make_mut(&mut principal).kind = kind;
        principal
    };
    let cases = [
        (
            "read key",
            principal_with_reporting("k", Access::Read, &["pg"], None, false),
        ),
        (
            "write key",
            principal_with_reporting("k", Access::Write, &["pg"], None, false),
        ),
        (
            "admin key",
            principal_with_reporting("k", Access::Admin, &[], None, false),
        ),
        (
            "oauth grant",
            with_kind(CredentialKind::OAuth {
                client_id: None,
                client_name: None,
            }),
        ),
        (
            "console session",
            with_kind(CredentialKind::Session {
                user_id: "u".to_string(),
            }),
        ),
    ];
    for (kind, principal) in &cases {
        let listed = names(&server, Some(principal));
        assert_hides_runner_tools(kind, &listed);
        assert_eq!(listed.len(), all - RUNNER_ONLY.len(), "{kind}");
    }
    // No principal at all (no auth layer) fails closed.
    assert_hides_runner_tools("no principal", &names(&server, None));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reporting_key_lists_every_tool_the_runner_contract_needs() {
    for coordination in [false, true] {
        let mut config = Config::default();
        config.coordination.enabled = coordination;
        let test = app_with(&[("pg", &[])], config).await;
        let server = OkfServer::new(Arc::clone(&test.app));
        let runner = principal_with_reporting("runner", Access::Read, &["pg"], None, true);
        let listed = names(&server, Some(&runner));
        for allowed in ALLOWED {
            assert!(
                listed.iter().any(|name| name == allowed.name()),
                "coordination {coordination}: the runner's key lacks {}",
                allowed.name()
            );
        }
        // An ordinary key is missing exactly the runner-only tools.
        let ordinary = principal_with_reporting("k", Access::Write, &["pg"], None, false);
        let missing: Vec<&str> = ALLOWED
            .iter()
            .map(|allowed| allowed.name())
            .filter(|name| !names(&server, Some(&ordinary)).iter().any(|n| n == name))
            .collect();
        assert_eq!(missing.len(), RUNNER_ONLY.len(), "{missing:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn tools_list_over_http_follows_the_key_and_a_hidden_call_is_still_refused() {
    let test = app_with(&[("pg", &[])], Config::default()).await;
    let ordinary = stored_secret(&test, "plain", Access::Write, &["pg"], false).await;
    let runner = stored_secret(&test, "runner", Access::Read, &["pg"], true).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let endpoint = format!("http://{}/mcp", listener.local_addr().expect("address"));
    let shutdown = CancellationToken::new();
    let server = tokio::spawn(crate::http::serve_with(
        Arc::clone(&test.app),
        listener,
        shutdown.clone(),
        crate::http::ServeOptions::NO_WORKER,
    ));

    let listed_by = |probe: McpProbe| async move {
        let answer = probe.request("tools/list", json!({})).await;
        let names: Vec<String> = answer["result"]["tools"]
            .as_array()
            .expect("tools")
            .iter()
            .map(|tool| tool["name"].as_str().expect("a name").to_string())
            .collect();
        (probe, names)
    };
    let (plain_probe, plain) = listed_by(McpProbe::open(&endpoint, &ordinary).await).await;
    let (_runner_probe, reporting) = listed_by(McpProbe::open(&endpoint, &runner).await).await;
    assert_hides_runner_tools("ordinary key", &plain);
    for tool in RUNNER_ONLY {
        assert!(
            reporting.iter().any(|name| name == tool),
            "runner lacks {tool}"
        );
    }

    // The hidden tool still answers, and still refuses this key.
    let refused: Value = plain_probe
        .call(
            "maintenance_claim",
            json!({"catalog": "pg", "idempotency_key": "k1"}),
        )
        .await;
    assert_eq!(refused["result"]["isError"], json!(true), "{refused}");

    shutdown.cancel();
    server.await.expect("the server stops").expect("clean stop");
}
