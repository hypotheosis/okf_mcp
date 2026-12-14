use std::sync::{Arc, Mutex};

use axum::{
    extract::State,
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    routing::post,
    Json, Router,
};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use super::*;
use crate::investigator::{error::RunnerError, proposal::proposal_schema, types::ModelRequest};

/// One scripted reply: status, extra headers, body.
type Reply = (StatusCode, Vec<(&'static str, String)>, String);

#[derive(Clone, Default)]
struct Script {
    replies: Arc<Mutex<Vec<Reply>>>,
    seen: Arc<Mutex<Vec<(HeaderMap, Value)>>>,
}

async fn handle(
    State(s): State<Script>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    s.seen.lock().unwrap().push((headers, body));
    let (status, extra, text) = s.replies.lock().unwrap().remove(0);
    let mut response = (status, text).into_response();
    for (name, value) in extra {
        response.headers_mut().insert(name, value.parse().unwrap());
    }
    response
}

async fn serve(replies: Vec<Reply>) -> (String, Script) {
    let script = Script {
        replies: Arc::new(Mutex::new(replies)),
        ..Script::default()
    };
    let app = Router::new()
        .route("/v1/chat/completions", post(handle))
        .with_state(script.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (base, script)
}

fn completion(finish: &str, content: &str) -> String {
    json!({
        "choices": [{"finish_reason": finish, "message": {"content": content}}],
        "usage": {"prompt_tokens": 81, "completion_tokens": 270,
                  "prompt_tokens_details": {"cached_tokens": 5, "created_cache_tokens": 7}}
    })
    .to_string()
}

const PROPOSAL: &str = r#"{"summary":"nothing found","findings":[]}"#;

fn adapter(base: &str) -> OpenAiCompatibleAdapter {
    OpenAiCompatibleAdapter::loopback(base, "test-model", 1_000, 5, "test-only-key")
}

fn request() -> ModelRequest {
    ModelRequest {
        prompt: "packet".into(),
        model: "test-model".into(),
        budget_usd: None,
    }
}

#[tokio::test]
async fn sends_a_strict_schema_request_and_maps_usage() {
    let (base, script) = serve(vec![(StatusCode::OK, vec![], completion("stop", PROPOSAL))]).await;
    let result = adapter(&base)
        .infer(request(), CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(result.proposal.summary, "nothing found");
    assert_eq!((result.usage.input, result.usage.output), (81, 270));
    assert_eq!(
        (result.usage.cache_read, result.usage.cache_creation),
        (5, 7)
    );
    assert_eq!(result.usage.cost_microusd, 0);
    let seen = script.seen.lock().unwrap();
    let (headers, body) = &seen[0];
    assert_eq!(headers["authorization"], "Bearer test-only-key");
    assert_eq!(body["model"], "test-model");
    assert_eq!(body["max_tokens"], 1_000);
    assert_eq!(
        body["messages"],
        json!([{"role": "user", "content": "packet"}])
    );
    assert_eq!(body["response_format"]["type"], "json_schema");
    assert_eq!(body["response_format"]["json_schema"]["strict"], true);
    assert_eq!(
        body["response_format"]["json_schema"]["schema"],
        proposal_schema()
    );
}

#[tokio::test]
async fn maps_failures_to_fixed_codes() {
    let too_big = "x".repeat(BODY_CAP + 1);
    for (reply, expected) in [
        (
            (StatusCode::OK, vec![], completion("length", "")),
            RunnerError::Truncated,
        ),
        (
            (StatusCode::OK, vec![], "not json".to_string()),
            RunnerError::ProviderReply,
        ),
        (
            (StatusCode::OK, vec![], json!({"choices": []}).to_string()),
            RunnerError::ProviderReply,
        ),
        (
            (StatusCode::OK, vec![], too_big),
            RunnerError::ProviderReply,
        ),
        (
            (
                StatusCode::OK,
                vec![],
                completion("stop", "{\"summary\":1}"),
            ),
            RunnerError::InvalidProposal,
        ),
        (
            (StatusCode::BAD_REQUEST, vec![], "secret detail".to_string()),
            RunnerError::ProviderHttp,
        ),
        (
            (
                StatusCode::FOUND,
                vec![("location", "http://example.com/".into())],
                String::new(),
            ),
            RunnerError::ProviderHttp,
        ),
    ] {
        let (base, _) = serve(vec![reply]).await;
        let error = adapter(&base)
            .infer(request(), CancellationToken::new())
            .await
            .err();
        assert_eq!(error, Some(expected));
    }
}

#[tokio::test(start_paused = true)]
async fn retries_busy_replies_then_succeeds_or_gives_up() {
    let busy = |after: Option<&str>| {
        (
            StatusCode::TOO_MANY_REQUESTS,
            after
                .map(|a| vec![("retry-after", a.to_string())])
                .unwrap_or_default(),
            String::new(),
        )
    };
    let (base, script) = serve(vec![
        busy(Some("1")),
        (StatusCode::OK, vec![], completion("stop", PROPOSAL)),
    ])
    .await;
    assert!(adapter(&base)
        .infer(request(), CancellationToken::new())
        .await
        .is_ok());
    assert_eq!(script.seen.lock().unwrap().len(), 2);

    let (base, script) = serve(vec![
        busy(None),
        (StatusCode::BAD_GATEWAY, vec![], String::new()),
        busy(Some("999")),
    ])
    .await;
    assert_eq!(
        adapter(&base)
            .infer(request(), CancellationToken::new())
            .await
            .err(),
        Some(RunnerError::ProviderBusy)
    );
    assert_eq!(script.seen.lock().unwrap().len(), 3);
}

#[tokio::test]
async fn cancellation_wins_during_a_request() {
    // A server that never answers.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let _keep = listener.accept().await;
        std::future::pending::<()>().await
    });
    let cancel = CancellationToken::new();
    let call = tokio::spawn({
        let cancel = cancel.clone();
        async move { adapter(&base).infer(request(), cancel).await }
    });
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    cancel.cancel();
    let result = crate::test_net::bounded("the cancelled provider call", call).await;
    assert_eq!(result.unwrap().err(), Some(RunnerError::Cancelled));
}

#[test]
fn deadline_covers_every_attempt_and_wait() {
    let adapter = OpenAiCompatibleAdapter::loopback("http://127.0.0.1:1/v1", "m", 1, 5, "k");
    assert_eq!(
        adapter.deadline(),
        std::time::Duration::from_secs(3 * 5 + 2 * 60 + 10)
    );
}
