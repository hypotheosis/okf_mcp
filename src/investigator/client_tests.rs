use super::*;
use crate::{
    investigator::{contract::ALLOWED, types::AllowedTool},
    mcp::OkfServer,
};
use axum::{
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
    Json, Router,
};
use serde_json::json;
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc, Mutex,
};

struct Fake {
    endpoint: String,
    state: Arc<FakeState>,
    task: tokio::task::JoinHandle<()>,
}
struct FakeState {
    calls: Mutex<Vec<Value>>,
    result: Mutex<Value>,
    /// Scripted `tools/call` replies, served first-in first-out before `result`.
    queued: Mutex<std::collections::VecDeque<Value>>,
    status: Mutex<Option<StatusCode>>,
    malformed_init: Mutex<bool>,
    init_status: Mutex<Option<StatusCode>>,
    redirect: Mutex<Option<String>>,
    pagination: Mutex<&'static str>,
    page_delay: Mutex<bool>,
    /// Holds every page list after the first while `page_delay` is set, until
    /// a test adds a permit (issue #500: a timed hold raced the test's deadline).
    page_gate: tokio::sync::Semaphore,
    lists: AtomicUsize,
    credentials: AtomicUsize,
    delay: Mutex<bool>,
    sse: Mutex<bool>,
}
impl Drop for Fake {
    fn drop(&mut self) {
        self.task.abort();
    }
}
impl Fake {
    async fn start() -> Self {
        let state = Arc::new(FakeState {
            calls: Mutex::new(vec![]),
            result: Mutex::new(json!({"content":[],"structuredContent":{"hits":[],"skipped":[]}})),
            queued: Mutex::new(Default::default()),
            status: Mutex::new(None),
            malformed_init: Mutex::new(false),
            init_status: Mutex::new(None),
            redirect: Mutex::new(None),
            pagination: Mutex::new("none"),
            page_delay: Mutex::new(false),
            page_gate: tokio::sync::Semaphore::new(0),
            lists: AtomicUsize::new(0),
            credentials: AtomicUsize::new(0),
            delay: Mutex::new(false),
            sse: Mutex::new(false),
        });
        let router = Router::new()
            .route("/mcp", post(handle))
            .with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}/mcp", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        Self {
            endpoint,
            state,
            task,
        }
    }
    async fn client(&self) -> Result<McpClient, RunnerError> {
        McpClient::loopback(&self.endpoint, "pg", "test-token").await
    }
    async fn directory_client(&self) -> Result<McpClient, RunnerError> {
        McpClient::loopback_directory(&self.endpoint, "test-token").await
    }
    /// Queues one `list_catalogs` page as the server would answer it.
    fn queue_page(&self, page: Value) {
        let reply = json!({"content":[],"structuredContent":page});
        self.state.queued.lock().unwrap().push_back(reply);
    }
}
async fn handle(
    State(state): State<Arc<FakeState>>,
    headers: HeaderMap,
    Json(request): Json<Value>,
) -> Response {
    if headers.contains_key("authorization") {
        state.credentials.fetch_add(1, Ordering::SeqCst);
    }
    if let Some(location) = state.redirect.lock().unwrap().clone() {
        return (StatusCode::TEMPORARY_REDIRECT, [("location", location)]).into_response();
    }
    let method = request["method"].as_str().unwrap_or("");
    if method == "tools/call" {
        state.calls.lock().unwrap().push(request.clone());
    }
    if let Some(status) = *state.status.lock().unwrap() {
        return (status, "REMOTE_SECRET").into_response();
    }
    if method == "initialize" {
        if let Some(status) = *state.init_status.lock().unwrap() {
            return (status, "REMOTE_SECRET").into_response();
        }
    }
    if method == "initialize" && *state.malformed_init.lock().unwrap() {
        return Json(json!({"jsonrpc":"2.0","id":request["id"],"result":{"protocolVersion":17}}))
            .into_response();
    }
    let result = match method {
        "discovery/discover" | "discover" => return Json(json!({"jsonrpc":"2.0","id":request["id"],"error":{"code":-32601,"message":"Method not found"}})).into_response(),
        "initialize" => json!({"protocolVersion":"2025-03-26","capabilities":{"tools":{}},"serverInfo":{"name":"fake","version":"1"}}),
        "notifications/initialized" | "notifications/cancelled" => return StatusCode::ACCEPTED.into_response(),
        "tools/list" => {
            let index = state.lists.fetch_add(1, Ordering::SeqCst);
            let delay = *state.page_delay.lock().unwrap();
            if delay && index > 0 {
                // Held until the test releases it; the outer bound only ends a
                // stuck test.
                if let Ok(Ok(permit)) = tokio::time::timeout(
                    std::time::Duration::from_secs(60),
                    state.page_gate.acquire(),
                )
                .await
                {
                    permit.forget();
                }
            }
            let tools = OkfServer::tools().list_all();
            match *state.pagination.lock().unwrap() {
                "pages" if index == 0 => json!({"tools":&tools[..20],"nextCursor":"next"}),
                "pages" => json!({"tools":&tools[20..]}),
                "cycle" => json!({"tools":[],"nextCursor":"same"}),
                "endless" => json!({"tools":[],"nextCursor":format!("page{index}")}),
                _ => json!({"tools":tools}),
            }
        }
        "tools/call" => {
            let delay = *state.delay.lock().unwrap();
            if delay { tokio::time::sleep(std::time::Duration::from_secs(30)).await; }
            let queued = state.queued.lock().unwrap().pop_front();
            queued.unwrap_or_else(|| state.result.lock().unwrap().clone())
        }
        _ => return StatusCode::BAD_REQUEST.into_response(),
    };
    let response = json!({"jsonrpc":"2.0","id":request["id"],"result":result});
    if method == "tools/call" && *state.sse.lock().unwrap() {
        return (
            [("content-type", "text/event-stream")],
            format!("data: {response}\n\n"),
        )
            .into_response();
    }
    if method == "initialize" {
        return ([("mcp-session-id", "test-session")], Json(response)).into_response();
    }
    Json(response).into_response()
}
#[tokio::test]
async fn investigator_client_paginated_setup_can_be_dropped_at_deadline_or_cancel() {
    for cancelled in [false, true] {
        let fake = Fake::start().await;
        *fake.state.pagination.lock().unwrap() = "pages";
        *fake.state.page_delay.lock().unwrap() = true;
        let cancel = tokio_util::sync::CancellationToken::new();
        let signal = cancel.clone();
        // Set once the second page list is in flight: the deadline below
        // counts from here, not from the start, so a loaded machine that is
        // slow to reach it neither fires the deadline before the cancel nor
        // before the second list (issue #500).
        let reached = tokio_util::sync::CancellationToken::new();
        let reached_signal = reached.clone();
        let state = fake.state.clone();
        let trigger = tokio::spawn(async move {
            while state.lists.load(Ordering::SeqCst) < 2 {
                tokio::task::yield_now().await;
            }
            reached_signal.cancel();
            if cancelled {
                signal.cancel();
            }
        });
        let deadline = async {
            reached.cancelled().await;
            if cancelled {
                // The cancel decides this round; the deadline never fires.
                std::future::pending::<()>().await;
            }
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        };
        let result = tokio::select! {
            _ = cancel.cancelled() => Err(RunnerError::Cancelled),
            () = deadline => Err(RunnerError::Budget),
            result = fake.client() => result.map(|_| ()),
        };
        // The setup future is dropped; only now may the held page answer, so
        // it can never win against the deadline or the cancel.
        fake.state.page_gate.add_permits(1);
        assert_eq!(
            result,
            Err(if cancelled {
                RunnerError::Cancelled
            } else {
                RunnerError::Budget
            })
        );
        assert_eq!(fake.state.lists.load(Ordering::SeqCst), 2);
        assert!(fake.state.calls.lock().unwrap().is_empty());
        tokio::time::timeout(std::time::Duration::from_secs(1), trigger)
            .await
            .unwrap()
            .unwrap();
    }
}

fn request(tool: AllowedTool, args: Value) -> ToolRequest {
    ToolRequest { tool, args }
}
fn search() -> ToolRequest {
    request(AllowedTool::Search, json!({"query":"catalog"}))
}

#[tokio::test]
async fn investigator_client_rejects_redirects_and_cross_catalog() {
    let foreign = Fake::start().await;
    let fake = Fake::start().await;
    *fake.state.redirect.lock().unwrap() = Some(foreign.endpoint.clone());
    assert!(fake.client().await.is_err());
    assert_eq!(foreign.state.credentials.load(Ordering::SeqCst), 0);
    *fake.state.redirect.lock().unwrap() = None;
    let mut client = fake.client().await.unwrap();
    assert!(client.call(search()).await.is_ok());
    assert_eq!(
        fake.state.calls.lock().unwrap()[0]["params"]["arguments"]["catalogs"],
        json!(["pg"])
    );
    *fake.state.result.lock().unwrap() = json!({"content":[],"structuredContent":{"hits":[{"catalog":"other","path":"/x.md"}],"skipped":[]}});
    assert_eq!(client.call(search()).await, Err(RunnerError::Contract));
}

#[test]
fn investigator_client_has_no_write_dispatch() {
    let allowed_tool_names: Vec<_> = ALLOWED.iter().map(AllowedTool::name).collect();
    assert_eq!(allowed_tool_names.len(), 10);
    for name in [
        "publish",
        "maintenance_dispose",
        "edit_document",
        "open_changeset",
    ] {
        assert!(!allowed_tool_names.contains(&name));
        assert!(serde_json::from_value::<AllowedTool>(json!(name)).is_err());
    }
}

/// A `list_catalogs` entry as the server lists it.
fn listed(name: &str, suspended: bool) -> Value {
    json!({
        "name": name, "display_name": "", "label": name, "description": "",
        "files": 1, "last_change": null,
        "suspended": suspended.then(|| json!({"team":"t","team_label":"T","notice":null})),
    })
}

fn directory_entry(name: &str, suspended: bool, unavailable: bool) -> DirectoryEntry {
    DirectoryEntry {
        name: name.into(),
        suspended,
        unavailable,
    }
}

#[tokio::test]
async fn directory_client_pages_and_flags_catalogs() {
    let fake = Fake::start().await;
    let mut client = fake.directory_client().await.unwrap();
    // Page one is out of order and names `c` as unavailable; page two follows.
    fake.queue_page(json!({
        "catalogs": [listed("b", true), listed("a", false)], "next": "b",
        "selection": [], "write_target": null, "selection_error": null,
        "unavailable": ["c"],
    }));
    fake.queue_page(json!({
        "catalogs": [listed("d", false)],
        "selection": [], "write_target": null, "selection_error": null,
    }));
    assert_eq!(
        client.list_catalogs().await.unwrap(),
        vec![
            directory_entry("a", false, false),
            directory_entry("b", true, false),
            directory_entry("c", false, true),
            directory_entry("d", false, false),
        ]
    );
    let calls = fake.state.calls.lock().unwrap();
    assert_eq!(calls.len(), 2);
    // No catalog is injected, and the second page carries the cursor.
    assert_eq!(calls[0]["params"]["name"], "list_catalogs");
    assert_eq!(calls[0]["params"]["arguments"], json!({}));
    assert_eq!(calls[1]["params"]["arguments"], json!({"after": "b"}));
}

#[tokio::test]
async fn directory_client_refuses_a_repeated_cursor() {
    let fake = Fake::start().await;
    let mut client = fake.directory_client().await.unwrap();
    for _ in 0..2 {
        fake.queue_page(json!({
            "catalogs": [listed("a", false)], "next": "same",
            "selection": [], "write_target": null, "selection_error": null,
        }));
    }
    assert_eq!(client.list_catalogs().await, Err(RunnerError::Contract));
    // The first page and its repeat were fetched; no third call was made.
    assert_eq!(fake.state.calls.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn directory_client_stops_at_one_hundred_pages() {
    let fake = Fake::start().await;
    let mut client = fake.directory_client().await.unwrap();
    // 101 pages, each naming a new cursor: the 100th page still has a `next`.
    for n in 0..101 {
        fake.queue_page(json!({
            "catalogs": [listed(&format!("c{n:03}"), false)], "next": format!("p{n}"),
            "selection": [], "write_target": null, "selection_error": null,
        }));
    }
    assert_eq!(client.list_catalogs().await, Err(RunnerError::Contract));
    assert_eq!(fake.state.calls.lock().unwrap().len(), 100);
    // The last allowed page is the hundredth: one that ends there succeeds.
    let fake = Fake::start().await;
    let mut client = fake.directory_client().await.unwrap();
    for n in 0..100 {
        let mut page = json!({
            "catalogs": [listed(&format!("c{n:03}"), false)],
            "selection": [], "write_target": null, "selection_error": null,
        });
        if n < 99 {
            page["next"] = json!(format!("p{n}"));
        }
        fake.queue_page(page);
    }
    assert_eq!(client.list_catalogs().await.unwrap().len(), 100);
}

#[tokio::test]
async fn directory_client_lists_a_repeated_catalog_once() {
    let fake = Fake::start().await;
    let mut client = fake.directory_client().await.unwrap();
    // `a` is normal on page one and suspended on page two; `b` is normal on
    // page one and unavailable on page two; `c` repeats with no flag.
    fake.queue_page(json!({
        "catalogs": [listed("b", false), listed("a", false), listed("c", false)], "next": "n",
        "selection": [], "write_target": null, "selection_error": null,
    }));
    fake.queue_page(json!({
        "catalogs": [listed("a", true), listed("c", false)], "unavailable": ["b"],
        "selection": [], "write_target": null, "selection_error": null,
    }));
    assert_eq!(
        client.list_catalogs().await.unwrap(),
        vec![
            directory_entry("a", true, false),
            directory_entry("b", false, true),
            directory_entry("c", false, false),
        ]
    );
}

#[tokio::test]
async fn connect_directory_refuses_an_unsafe_endpoint_before_any_request() {
    let fake = Fake::start().await;
    let secrets = Secrets::for_test("test-token");
    // The fake serves plain HTTP on loopback: a request would be counted.
    let unsafe_endpoints = [
        fake.endpoint.clone(),
        "https://alice:secret@example.com/mcp".to_owned(),
        "https://:secret@example.com/mcp".to_owned(),
        "https://example.com/mcp#frag".to_owned(),
        "https://".to_owned(),
        "ftp://example.com/mcp".to_owned(),
        "not a url".to_owned(),
    ];
    for endpoint in unsafe_endpoints {
        assert!(
            matches!(
                connect_directory(&endpoint, &secrets).await,
                Err(RunnerError::Config)
            ),
            "{endpoint}"
        );
    }
    assert_eq!(fake.state.credentials.load(Ordering::SeqCst), 0);
    assert_eq!(fake.state.lists.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn directory_client_cannot_call_any_other_tool() {
    let fake = Fake::start().await;
    let mut client = fake.directory_client().await.unwrap();
    for tool in ALLOWED
        .into_iter()
        .filter(|tool| *tool != AllowedTool::ListCatalogs)
    {
        let args = json!({"query": "x", "path": "/a.md", "work_id": "w"});
        assert_eq!(
            client.call(request(tool, args)).await,
            Err(RunnerError::Contract),
            "{}",
            tool.name()
        );
    }
    // Refused before anything was sent, so the connection is still usable.
    assert!(fake.state.calls.lock().unwrap().is_empty());
    fake.queue_page(json!({
        "catalogs": [], "selection": [], "write_target": null, "selection_error": null,
    }));
    assert_eq!(client.list_catalogs().await, Ok(vec![]));
}

#[tokio::test]
async fn directory_client_rejects_a_catalog_argument_and_a_bad_page() {
    let fake = Fake::start().await;
    let mut client = fake.directory_client().await.unwrap();
    for args in [json!({"catalog": "pg"}), json!({"catalogs": ["pg"]})] {
        assert_eq!(
            client.call(request(AllowedTool::ListCatalogs, args)).await,
            Err(RunnerError::Contract)
        );
    }
    assert!(fake.state.calls.lock().unwrap().is_empty());
    fake.queue_page(json!({"catalogs": [{"label": "no name"}]}));
    assert_eq!(client.list_catalogs().await, Err(RunnerError::Contract));
}

#[tokio::test]
async fn investigator_client_pagination_and_cycle_cap() {
    for (mode, ok, pages) in [
        ("pages", true, 2),
        ("cycle", false, 2),
        ("endless", false, 10),
    ] {
        let fake = Fake::start().await;
        *fake.state.pagination.lock().unwrap() = mode;
        assert_eq!(fake.client().await.is_ok(), ok, "{mode}");
        assert_eq!(fake.state.lists.load(Ordering::SeqCst), pages);
    }
}

#[tokio::test]
async fn investigator_client_auth_revocation_and_no_mutation_retry() {
    for status in [StatusCode::UNAUTHORIZED, StatusCode::FORBIDDEN] {
        let fake = Fake::start().await;
        *fake.state.status.lock().unwrap() = Some(status);
        assert!(matches!(fake.client().await, Err(RunnerError::Permission)));
        *fake.state.status.lock().unwrap() = None;
        let mut client = fake.client().await.unwrap();
        *fake.state.status.lock().unwrap() = Some(status);
        assert_eq!(client.call(search()).await, Err(RunnerError::Permission));
        assert_eq!(client.call(search()).await, Err(RunnerError::Permission));
        assert_eq!(fake.state.calls.lock().unwrap().len(), 1);
    }
    for status in [StatusCode::NOT_FOUND, StatusCode::SERVICE_UNAVAILABLE] {
        let fake = Fake::start().await;
        let mut client = fake.client().await.unwrap();
        *fake.state.status.lock().unwrap() = Some(status);
        let expected = if status == StatusCode::NOT_FOUND {
            RunnerError::Contract
        } else {
            RunnerError::Transport
        };
        for attempt in 1..=2 {
            assert_eq!(
                client
                    .call(request(
                        AllowedTool::Claim,
                        json!({"idempotency_key":"key"})
                    ))
                    .await,
                Err(expected)
            );
            let expected_posts = if status == StatusCode::NOT_FOUND {
                1
            } else {
                attempt
            };
            assert_eq!(fake.state.calls.lock().unwrap().len(), expected_posts);
        }
        let calls = fake.state.calls.lock().unwrap();
        if calls.len() == 2 {
            assert_eq!(calls[0]["params"]["name"], calls[1]["params"]["name"]);
            assert_eq!(
                calls[0]["params"]["arguments"],
                calls[1]["params"]["arguments"]
            );
        }
    }
}

#[tokio::test]
async fn investigator_client_init_refusal_is_transport() {
    // A port held but never listened on: every connect is refused.
    let refused = crate::test_net::Refused::new();
    let endpoint = format!("http://{}/mcp", refused.address());
    let opened = crate::test_net::bounded(
        "the client's connect to a refusing address",
        McpClient::loopback(&endpoint, "pg", "synthetic"),
    )
    .await;
    assert!(
        matches!(opened, Err(RunnerError::Transport)),
        "{:?}",
        opened.err()
    );
}

#[tokio::test]
async fn investigator_client_init_http_failure_classification() {
    for legacy_phase in [false, true] {
        for (status, expected) in [
            (StatusCode::SERVICE_UNAVAILABLE, RunnerError::Transport),
            (StatusCode::TOO_MANY_REQUESTS, RunnerError::Transport),
            (StatusCode::UNAUTHORIZED, RunnerError::Permission),
            (StatusCode::FORBIDDEN, RunnerError::Permission),
        ] {
            let fake = Fake::start().await;
            if legacy_phase {
                *fake.state.init_status.lock().unwrap() = Some(status);
            } else {
                *fake.state.status.lock().unwrap() = Some(status);
            }
            assert_eq!(
                fake.client().await.err(),
                Some(expected),
                "{status}, legacy={legacy_phase}"
            );
            assert_eq!(
                fake.state.credentials.load(Ordering::SeqCst),
                1,
                "no implicit retry"
            );
            *fake.state.status.lock().unwrap() = None;
            *fake.state.init_status.lock().unwrap() = None;
            *fake.state.malformed_init.lock().unwrap() = true;
            assert_eq!(fake.client().await.err(), Some(RunnerError::Contract));
            *fake.state.malformed_init.lock().unwrap() = false;
            let mut client = fake.client().await.unwrap();
            assert!(client.call(search()).await.is_ok());
        }
    }
}

#[test]
fn investigator_client_init_final_error_is_causal() {
    fn transport() -> ClientInitializeError {
        ClientInitializeError::TransportError {
            error: rmcp::transport::DynamicTransportError::from_parts(
                "test",
                std::any::TypeId::of::<()>(),
                Box::new(StreamableHttpError::Client(RunnerError::Transport)),
            ),
            context: "test".into(),
        }
    }
    for fallback in [
        ClientInitializeError::ExpectedInitResult(None),
        ClientInitializeError::ConnectionClosed("untrusted remote detail".into()),
    ] {
        let error = ClientInitializeError::LegacyFallbackFailed {
            discover: Box::new(transport()),
            fallback: Box::new(fallback),
        };
        assert_eq!(initialization_failure(&error), RunnerError::Contract);
    }
    let error = ClientInitializeError::LegacyFallbackFailed {
        discover: Box::new(ClientInitializeError::ExpectedInitResult(None)),
        fallback: Box::new(transport()),
    };
    assert_eq!(initialization_failure(&error), RunnerError::Transport);
}

#[tokio::test]
async fn investigator_client_transient_does_not_override_later_outcome() {
    for outcome in ["success", "protocol", "auth", "closure"] {
        let fake = Fake::start().await;
        let mut client = fake.client().await.unwrap();
        *fake.state.status.lock().unwrap() = Some(StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(client.call(search()).await, Err(RunnerError::Transport));
        *fake.state.status.lock().unwrap() = None;
        match outcome {
            "protocol" => {
                *fake.state.result.lock().unwrap() =
                    json!({"content":[],"structuredContent":{"hits":"wrong","skipped":[]}})
            }
            "auth" => *fake.state.status.lock().unwrap() = Some(StatusCode::UNAUTHORIZED),
            "closure" => {
                *fake.state.sse.lock().unwrap() = true;
                *fake.state.result.lock().unwrap() = json!({"content":[],"structuredContent":{"hits":[{"catalog":"pg","path":"/x.md","snippet":"x".repeat(1_048_576)}],"skipped":[]}});
            }
            _ => {}
        }
        let result = client.call(search()).await;
        if outcome == "success" {
            assert!(result.is_ok());
            assert!(client.call(search()).await.is_ok());
            assert_eq!(fake.state.calls.lock().unwrap().len(), 3);
        } else {
            let expected = if outcome == "auth" {
                RunnerError::Permission
            } else {
                RunnerError::Contract
            };
            assert_eq!(result, Err(expected));
            assert_eq!(client.call(search()).await, Err(expected));
            assert_eq!(fake.state.calls.lock().unwrap().len(), 2);
        }
    }
}

#[tokio::test]
async fn investigator_client_structured_only_and_payload_caps() {
    let fake = Fake::start().await;
    for (result, sse) in [
        (
            json!({"content":[{"type":"text","text":"{\"hits\":[],\"skipped\":[]}"}]}),
            false,
        ),
        (
            json!({"content":[],"structuredContent":{"hits":"bad","skipped":[]}}),
            false,
        ),
        (
            json!({"content":[],"isError":true,"structuredContent":{"hits":[],"skipped":[]}}),
            false,
        ),
        (
            json!({"content":[],"structuredContent":{"hits":[{"catalog":"pg","path":"/x.md","snippet":"x".repeat(1_048_576)}],"skipped":[]}}),
            false,
        ),
        (
            json!({"content":[],"structuredContent":{"hits":[{"catalog":"pg","path":"/x.md","snippet":"x".repeat(1_048_576)}],"skipped":[]}}),
            true,
        ),
    ] {
        let mut client = fake.client().await.unwrap();
        *fake.state.result.lock().unwrap() = result;
        *fake.state.sse.lock().unwrap() = sse;
        assert!(client.call(search()).await.is_err());
    }
}

#[tokio::test]
async fn investigator_client_sse_cap_is_fatal_without_retry_or_timeout() {
    let fake = Fake::start().await;
    let mut client = fake.client().await.unwrap();
    *fake.state.sse.lock().unwrap() = true;
    assert!(
        client.call(search()).await.is_ok(),
        "small SSE response is supported"
    );
    *fake.state.result.lock().unwrap() = json!({"content":[],"structuredContent":{"hits":[{"catalog":"pg","path":"/x.md","snippet":"x".repeat(1_048_576)}],"skipped":[]}});
    let start = std::time::Instant::now();
    assert_eq!(client.call(search()).await, Err(RunnerError::Contract));
    assert!(start.elapsed() < std::time::Duration::from_secs(2));
    assert_eq!(client.call(search()).await, Err(RunnerError::Contract));
    assert_eq!(fake.state.calls.lock().unwrap().len(), 2);
}

#[test]
fn investigator_client_proxy_environment_is_not_inherited() {
    // A held, unlistened port: a proxy that would be dialled is refused, and
    // nothing else can answer there. Held until the child exits.
    let refusing = crate::test_net::Refused::new();
    let proxy = format!("http://{}", refusing.address());
    let result = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--ignored",
            "--exact",
            "investigator::client::tests::investigator_client_proxy_child",
        ])
        .env("HTTP_PROXY", &proxy)
        .env("http_proxy", &proxy)
        .env("HTTPS_PROXY", &proxy)
        .env("https_proxy", &proxy)
        .env("ALL_PROXY", &proxy)
        .env("all_proxy", &proxy)
        .env("NO_PROXY", "")
        .env("no_proxy", "")
        .env("OKF_MAINTENANCE_TOKEN", "synthetic-test-token")
        .env("ANTHROPIC_API_KEY", "synthetic-unused-provider-key")
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stdout)
    );
}

#[tokio::test]
#[ignore = "run by isolated proxy-environment parent"]
async fn investigator_client_proxy_child() {
    let mut config: RunnerConfig = serde_json::from_value(json!({
        "endpoint":"https://localhost:1/mcp", "catalog":"pg", "claude_binary":"/unused/claude",
        "expected_claude_version":"test", "model":"unused", "state_dir":"/unused/state"
    }))
    .unwrap();
    let secrets = Secrets::from_env(&config.provider).unwrap();
    assert!(matches!(
        connect(&config, &secrets).await,
        Err(RunnerError::Config)
    ));
    config.allow_model_upload = true;
    config.claude_mut().acknowledge_inflight_budget_overshoot = true;
    for endpoint in [
        "http://127.0.0.1:1/mcp",
        "https://u:p@localhost:1/mcp",
        "https://localhost:1/mcp#fragment",
    ] {
        config.endpoint = endpoint.into();
        assert!(matches!(
            connect(&config, &secrets).await,
            Err(RunnerError::Config)
        ));
    }
    let fake = Fake::start().await;
    let mut client = fake.client().await.unwrap();
    assert!(client.call(search()).await.is_ok());
}

#[tokio::test]
async fn investigator_client_protocol_fields_not_quoted_catalogs() {
    let fake = Fake::start().await;
    let mut client = fake.client().await.unwrap();
    for args in [
        json!({"query":"q","catalogs":["other"]}),
        json!({"query":"q","catalog":"pg"}),
        json!({"query":"q","actor":"caller"}),
        json!({"query":"q","changeset":"draft"}),
    ] {
        assert!(client
            .call(request(AllowedTool::Search, args))
            .await
            .is_err());
    }
    assert!(fake.state.calls.lock().unwrap().is_empty());
    *fake.state.result.lock().unwrap() = json!({"content":[],"structuredContent":{"catalog":"pg","catalog_label":"pg","path":"/x.md","lines":1,"chars":14,"truncated":false,"body":"catalog: other","frontmatter":{"catalog":"quoted-other","nested":{"catalogs":["other"]}}}});
    assert!(client
        .call(request(AllowedTool::GetConcept, json!({"path":"/x.md"})))
        .await
        .is_ok());
    *fake.state.result.lock().unwrap() = json!({"content":[],"structuredContent":{"catalog":"pg","pin":{"path":"/x.md","revision":0},"content":"catalog: other","outdated":false}});
    assert!(client
        .call(request(
            AllowedTool::ReadRevision,
            json!({"path":"/x.md","revision":1})
        ))
        .await
        .is_err());
}

#[tokio::test]
async fn investigator_client_https_verifies_certificate_without_provider_panic() {
    use std::process::Stdio;
    let directory = tempfile::tempdir().unwrap();
    let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
    std::fs::write(directory.path().join("cert.pem"), cert.cert.pem()).unwrap();
    std::fs::write(
        directory.path().join("key.pem"),
        cert.signing_key.serialize_pem(),
    )
    .unwrap();
    // s_server picks its own port (`:0`) and announces it on stdout as
    // `ACCEPT <address>` once it listens, so no port is reserved and dropped
    // first. (`-quiet` would hide that line.)
    let mut server = tokio::process::Command::new("openssl")
        .args([
            "s_server",
            "-accept",
            "127.0.0.1:0",
            "-cert",
            "cert.pem",
            "-key",
            "key.pem",
            "-www",
        ])
        .current_dir(directory.path())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .expect("openssl TLS test prerequisite");
    // Kept alive to the end of the test: dropping it would close the pipe and
    // s_server would die writing to it.
    let mut announcements = tokio::io::BufReader::new(server.stdout.take().expect("piped stdout"));
    let address: std::net::SocketAddr =
        crate::test_net::bounded("s_server to announce its port", async {
            use tokio::io::AsyncBufReadExt;
            let mut line = String::new();
            loop {
                line.clear();
                let read = announcements.read_line(&mut line).await.unwrap();
                assert!(read > 0, "TLS server exited before it listened");
                if let Some(address) = line.trim().strip_prefix("ACCEPT ") {
                    break address.parse().expect("s_server's announced address");
                }
            }
        })
        .await;
    let endpoint = format!("https://localhost:{}/mcp", address.port());
    let error = crate::test_net::bounded(
        "the TLS server's answer to a GET",
        http_client().unwrap().get(&endpoint).send(),
    )
    .await
    .unwrap_err();
    assert!(error.is_connect());
    let details = format!("{error:?}");
    assert!(
        details.contains("UnknownIssuer") || details.contains("unknown issuer"),
        "{details}"
    );
    let opened = crate::test_net::bounded(
        "the client's open against the TLS server",
        McpClient::open(&endpoint, Some("pg"), "synthetic"),
    )
    .await;
    assert!(opened.is_err());
    server.kill().await.unwrap();
    server.wait().await.unwrap();
}

#[tokio::test]
async fn investigator_client_test_http_gate_is_loopback_only() {
    for endpoint in [
        "http://example.com/mcp",
        "http://127.0.0.1/mcp#fragment",
        "http://u:p@127.0.0.1/mcp",
        "https://127.0.0.1/mcp",
    ] {
        assert!(matches!(
            McpClient::loopback(endpoint, "pg", "synthetic").await,
            Err(RunnerError::Config)
        ));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn investigator_client_real_slice1_http_nine_tools() {
    use crate::{
        config::Config,
        mcp::testing,
        store::keys::{self, Access, Grants, NewKey},
    };
    let text =
        "---\ntype: Note\ntitle: Alpha\ncatalog: quoted-other\n---\n# Alpha\nSynthetic evidence.\n";
    let app = testing::app_with(
        &[("pg", &[("a.md", text)]), ("other", &[("b.md", text)])],
        Config::default(),
    )
    .await;
    let key = keys::create(
        app.app.accounts().executor(),
        &NewKey {
            name: "reporter",
            access: Access::Read,
            maintenance_report: true,
            grants: Grants::Catalogs(&["pg".into()]),
            default_catalog: None,
            actor: "reporter",
            user: crate::db::TEST_USER,
            self_issued: false,
            expires_at: None,
            levels: &[],
        },
        &crate::store::audit::AuditActor::cli(),
        chrono::Utc::now(),
    )
    .await
    .unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/mcp", listener.local_addr().unwrap());
    let shutdown = tokio_util::sync::CancellationToken::new();
    let server = tokio::spawn(crate::http::serve_with(
        app.app.clone(),
        listener,
        shutdown.clone(),
        crate::http::ServeOptions::NO_WORKER,
    ));
    let mut client = McpClient::loopback(&endpoint, "pg", &key).await.unwrap();
    let tools = client.list_tools().await.unwrap();
    assert_eq!(tools.len(), 47);
    // The directory connection lists only the catalogs the key reaches, and
    // cannot read one.
    let mut directory = McpClient::loopback_directory(&endpoint, &key)
        .await
        .unwrap();
    assert_eq!(
        directory.list_catalogs().await.unwrap(),
        vec![DirectoryEntry {
            name: "pg".into(),
            suspended: false,
            unavailable: false
        }]
    );
    assert_eq!(directory.call(search()).await, Err(RunnerError::Contract));
    drop(directory);
    assert!(client.call(search()).await.is_ok());
    assert!(client
        .call(request(
            AllowedTool::GetConcept,
            json!({"path":"/a.md","links":true,"raw":true})
        ))
        .await
        .is_ok());
    assert!(client
        .call(request(AllowedTool::History, json!({"path":"/a.md"})))
        .await
        .is_ok());
    let claimed = client
        .call(request(
            AllowedTool::Claim,
            json!({"idempotency_key":"claim","batch_size":1}),
        ))
        .await
        .unwrap();
    let lease = claimed["leases"][0].clone();
    assert_eq!(lease["pin"]["revision"], 1);
    client
        .call(request(
            AllowedTool::Renew,
            json!({"work_id":lease["work_id"],"token":lease["token"],"idempotency_key":"renew"}),
        ))
        .await
        .unwrap();
    let pinned = client
        .call(request(AllowedTool::ReadRevision, lease["pin"].clone()))
        .await
        .unwrap();
    assert_eq!(pinned["content"], text);
    let submitted = client.call(request(AllowedTool::Submit, json!({"work_id":lease["work_id"],"token":lease["token"],"idempotency_key":"submit", "submission":{
        "outcome":"inconclusive","assessment":"unverifiable","summary":"Needs a person.",
        "evidence":[{"pin":lease["pin"],"excerpt":"Synthetic evidence."}],"findings":[]
    }}))).await.unwrap();
    assert_eq!(submitted["work_id"], lease["work_id"]);
    client.call(request(AllowedTool::Close, json!({"run_id":claimed["run_id"],"state":"completed","rationale":"Report only.","idempotency_key":"close"}))).await.unwrap();
    let report = client
        .call(request(
            AllowedTool::GetRun,
            json!({"run_id":claimed["run_id"]}),
        ))
        .await
        .unwrap();
    assert_eq!(report["run"]["state"], "completed");
    assert_eq!(report["work"][0]["assessment"], "unverifiable");
    crate::invalidate::testing::applied(&app.app, async {
        keys::revoke(
            app.app.accounts().executor(),
            "reporter",
            &crate::store::audit::AuditActor::cli(),
            chrono::Utc::now(),
        )
        .await
        .unwrap();
    })
    .await;
    assert_eq!(client.call(search()).await, Err(RunnerError::Permission));
    assert_eq!(client.call(search()).await, Err(RunnerError::Permission));
    drop(client);
    shutdown.cancel();
    tokio::time::timeout(std::time::Duration::from_secs(10), server)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn investigator_client_timeout() {
    let fake = Fake::start().await;
    let mut client = fake.client().await.unwrap();
    *fake.state.delay.lock().unwrap() = true;
    let start = std::time::Instant::now();
    assert_eq!(client.call(search()).await, Err(RunnerError::Transport));
    assert!(start.elapsed() < std::time::Duration::from_secs(12));
    assert_eq!(fake.state.calls.lock().unwrap().len(), 1);
}
