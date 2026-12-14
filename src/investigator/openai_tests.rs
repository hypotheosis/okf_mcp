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
use crate::investigator::{
    config::{FlatrateConfig, ReasoningEffort},
    error::RunnerError,
    proposal::proposal_schema,
    types::ModelRequest,
};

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
    assert_eq!((result.usage.input, result.usage.output), (69, 270));
    assert_eq!(
        (result.usage.cache_read, result.usage.cache_creation),
        (5, 7)
    );
    assert_eq!(result.usage.cost_microusd, 0);
    // 81 prompt tokens include the 5 cached and 7 cache-creation ones: the
    // supervisor's total (input + output + cache) must be 81 + 270, not 93 + 270.
    let usage = &result.usage;
    assert_eq!(
        usage.input + usage.output + usage.cache_creation + usage.cache_read,
        81 + 270
    );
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

fn busy(after: Option<&str>) -> Reply {
    (
        StatusCode::TOO_MANY_REQUESTS,
        after
            .map(|a| vec![("retry-after", a.to_string())])
            .unwrap_or_default(),
        String::new(),
    )
}

fn ok_reply() -> Reply {
    (StatusCode::OK, vec![], completion("stop", PROPOSAL))
}

#[tokio::test]
async fn cached_tokens_above_the_prompt_count_do_not_underflow() {
    let body = json!({
        "choices": [{"finish_reason": "stop", "message": {"content": PROPOSAL}}],
        "usage": {"prompt_tokens": 3, "completion_tokens": 1,
                  "prompt_tokens_details": {"cached_tokens": 5}}
    })
    .to_string();
    let (base, _) = serve(vec![(StatusCode::OK, vec![], body)]).await;
    let result = adapter(&base)
        .infer(request(), CancellationToken::new())
        .await
        .unwrap();
    assert_eq!((result.usage.input, result.usage.cache_read), (0, 5));
}

#[tokio::test(start_paused = true)]
async fn an_oversized_retry_after_on_the_first_reply_waits_the_cap() {
    let (base, script) = serve(vec![busy(Some("999")), ok_reply()]).await;
    let start = tokio::time::Instant::now();
    assert!(adapter(&base)
        .infer(request(), CancellationToken::new())
        .await
        .is_ok());
    let waited = start.elapsed();
    assert!(waited >= Duration::from_secs(60), "waited {waited:?}");
    assert!(waited < Duration::from_secs(61), "waited {waited:?}");
    assert_eq!(script.seen.lock().unwrap().len(), 2);
}

#[tokio::test(start_paused = true)]
async fn missing_retry_after_backs_off_two_then_four_seconds() {
    let (base, script) = serve(vec![busy(None), busy(None), ok_reply()]).await;
    let start = tokio::time::Instant::now();
    assert!(adapter(&base)
        .infer(request(), CancellationToken::new())
        .await
        .is_ok());
    let waited = start.elapsed();
    assert!(waited >= Duration::from_secs(6), "waited {waited:?}");
    assert!(waited < Duration::from_secs(7), "waited {waited:?}");
    assert_eq!(script.seen.lock().unwrap().len(), 3);
}

#[tokio::test(start_paused = true)]
async fn cancellation_during_a_retry_wait_sends_no_further_request() {
    let (base, script) = serve(vec![busy(Some("30")), ok_reply()]).await;
    let cancel = CancellationToken::new();
    let call = tokio::spawn({
        let cancel = cancel.clone();
        async move { adapter(&base).infer(request(), cancel).await }
    });
    let start = tokio::time::Instant::now();
    // Wait for the first request to arrive, bounded by real time. The paused
    // clock must not advance while the socket I/O is still in flight (it would
    // jump past the request timeout), so this yields instead of sleeping; the
    // deadline is a wall-clock one for the same reason. A call that ends before
    // sending anything fails the test at once.
    let deadline = std::time::Instant::now() + crate::test_net::STEP;
    while script.seen.lock().unwrap().is_empty() {
        assert!(!call.is_finished(), "infer ended before sending a request");
        assert!(
            std::time::Instant::now() < deadline,
            "the first request never arrived"
        );
        tokio::task::yield_now().await;
    }
    tokio::time::sleep(Duration::from_secs(1)).await;
    cancel.cancel();
    let result = crate::test_net::bounded("the cancelled retry wait", call).await;
    assert_eq!(result.unwrap().err(), Some(RunnerError::Cancelled));
    assert!(start.elapsed() < Duration::from_secs(30));
    // Well past the wait: still only the first request.
    tokio::time::sleep(Duration::from_secs(120)).await;
    assert_eq!(script.seen.lock().unwrap().len(), 1);
}

/// A flat-rate config's TOML, ending inside `[provider]` so a test can add keys.
fn flatrate_toml(base_url: &str) -> String {
    format!(
        r#"
        endpoint = "https://example.com/mcp"
        catalog = "pg"
        model = "test-model"
        state_dir = "/tmp/maintenance"
        allow_model_upload = true

        [provider]
        kind = "openai_compatible_flatrate"
        base_url = "{base_url}"
        "#
    )
}

fn flatrate_config(base_url: &str) -> RunnerConfig {
    toml::from_str(&flatrate_toml(base_url)).unwrap()
}

#[test]
fn new_builds_from_an_https_config_and_a_key() {
    let config = flatrate_config("https://gateway.example.com/v1");
    assert!(OpenAiCompatibleAdapter::new(
        &config,
        &Secrets::for_test("t").with_provider_key("key")
    )
    .is_ok());
}

#[test]
fn new_refuses_a_plain_http_endpoint() {
    let config = flatrate_config("http://gateway.example.com/v1");
    let result =
        OpenAiCompatibleAdapter::new(&config, &Secrets::for_test("t").with_provider_key("key"));
    assert_eq!(result.err(), Some(RunnerError::Config));
}

#[test]
fn new_refuses_url_credentials_and_empty_or_malformed_keys() {
    let with_credentials = flatrate_config("https://user:pass@gateway.example.com/v1");
    let good = flatrate_config("https://gateway.example.com/v1");
    let key = Secrets::for_test("t").with_provider_key("key");
    assert_eq!(
        OpenAiCompatibleAdapter::new(&with_credentials, &key).err(),
        Some(RunnerError::Config)
    );
    for bad in ["", "   ", "line\nbreak", "nul\0byte"] {
        assert_eq!(
            OpenAiCompatibleAdapter::new(&good, &Secrets::for_test("t").with_provider_key(bad))
                .err(),
            Some(RunnerError::Config),
            "key {bad:?}"
        );
    }
}

#[tokio::test]
async fn a_reply_without_usage_records_zeros() {
    let content = json!({"choices": [{"finish_reason": "stop", "message": {"content": PROPOSAL}}]});
    let variants = [
        content.clone(),
        json!({"choices": content["choices"], "usage": null}),
        json!({"choices": content["choices"], "usage": {}}),
        json!({"choices": content["choices"],
               "usage": {"prompt_tokens": 9, "completion_tokens": 4, "prompt_tokens_details": null}}),
        json!({"choices": content["choices"],
               "usage": {"prompt_tokens": 9, "completion_tokens": 4,
                         "prompt_tokens_details": {"cached_tokens": null}}}),
    ];
    let expected = [(0, 0), (0, 0), (0, 0), (9, 4), (9, 4)];
    for (variant, (input, output)) in variants.into_iter().zip(expected) {
        let (base, _) = serve(vec![(StatusCode::OK, vec![], variant.to_string())]).await;
        let usage = adapter(&base)
            .infer(request(), CancellationToken::new())
            .await
            .unwrap()
            .usage;
        assert_eq!(
            (
                usage.input,
                usage.output,
                usage.cache_creation,
                usage.cache_read,
                usage.cost_microusd
            ),
            (input, output, 0, 0, 0),
            "{variant}"
        );
    }
}

const KEY_SENTINEL: &str = "SENTINEL-KEY-7f3a91";
const PROMPT_SENTINEL: &str = "SENTINEL-PROMPT-c20d54";
const BODY_SENTINEL: &str = "SENTINEL-BODY-88be1e";

/// Runs one call at TRACE level against a stub that answers `reply`, and
/// returns the outcome with everything the adapter logged.
async fn logged_call(reply: Reply) -> (Result<ModelResult, RunnerError>, String) {
    let capture = crate::telemetry::subscriber::capture::Capture::default();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(capture.clone())
        .with_ansi(false)
        .with_max_level(tracing::Level::TRACE)
        .with_span_events(tracing_subscriber::fmt::format::FmtSpan::FULL)
        .finish();
    let _guard = crate::test_tracing::set_default(subscriber);
    let (base, _) = serve(vec![reply]).await;
    let adapter = OpenAiCompatibleAdapter::loopback(&base, "test-model", 1_000, 5, KEY_SENTINEL);
    let request = ModelRequest {
        prompt: PROMPT_SENTINEL.into(),
        model: "test-model".into(),
        budget_usd: None,
    };
    let result = adapter.infer(request, CancellationToken::new()).await;
    (result, capture.text())
}

#[tokio::test]
async fn neither_the_key_nor_the_prompt_nor_the_reply_body_is_logged() {
    let proposal = json!({"summary": BODY_SENTINEL, "findings": []}).to_string();
    let replies = [
        // Success.
        (StatusCode::OK, vec![], completion("stop", &proposal)),
        // Failures, each carrying the body sentinel.
        (StatusCode::BAD_REQUEST, vec![], BODY_SENTINEL.to_string()),
        (StatusCode::OK, vec![], BODY_SENTINEL.to_string()),
        (StatusCode::OK, vec![], completion("length", BODY_SENTINEL)),
        (
            StatusCode::OK,
            vec![],
            completion("stop", &format!("{{\"summary\":\"{BODY_SENTINEL}\"}}")),
        ),
    ];
    for reply in replies {
        let (result, logs) = logged_call(reply).await;
        // The capture works: the adapter's own span was logged.
        assert!(logs.contains("infer"), "nothing was captured: {logs}");
        for sentinel in [KEY_SENTINEL, PROMPT_SENTINEL, BODY_SENTINEL] {
            assert!(!logs.contains(sentinel), "{sentinel} leaked into: {logs}");
        }
        if let Err(error) = result {
            let shown = format!("{error} {error:?}");
            for sentinel in [KEY_SENTINEL, PROMPT_SENTINEL, BODY_SENTINEL] {
                assert!(!shown.contains(sentinel), "{sentinel} in the error");
            }
        }
    }
}

#[tokio::test]
async fn an_unfinished_reply_logs_a_closed_finish_reason_and_the_output_tokens() {
    for (finish, expected) in [
        (json!("length"), "length"),
        (json!("content_filter"), "content_filter"),
        (json!("tool_calls"), "tool_calls"),
        (json!("function_call"), "function_call"),
        (json!(BODY_SENTINEL), "other"),
        (Value::Null, "missing"),
    ] {
        // Arrange: a reply that stops for `finish`, with usage.
        let body = json!({
            "choices": [{"finish_reason": finish, "message": {"content": BODY_SENTINEL}}],
            "usage": {"prompt_tokens": 81, "completion_tokens": 16_000}
        })
        .to_string();
        // Act
        let (result, logs) = logged_call((StatusCode::OK, vec![], body)).await;
        // Assert: still `truncated`, and one line on the provider target that
        // names only the closed code and the token count.
        assert_eq!(result.err(), Some(RunnerError::Truncated), "{expected}");
        let line = logs
            .lines()
            .find(|line| line.contains("provider reply not finished"))
            .unwrap_or_else(|| panic!("no line for {expected}: {logs}"));
        assert!(line.contains("WARN"), "{line}");
        assert!(line.contains(PROVIDER_LOG_TARGET), "{line}");
        assert!(
            line.contains(&format!("finish_reason=\"{expected}\"")),
            "{line}"
        );
        assert!(line.contains("completion_tokens=16000"), "{line}");
        assert!(!logs.contains(BODY_SENTINEL), "{logs}");
    }
}

#[tokio::test]
async fn an_unfinished_reply_without_usage_logs_zero_output_tokens() {
    let body = json!({"choices": [{"finish_reason": "length", "message": {"content": ""}}]});
    let (result, logs) = logged_call((StatusCode::OK, vec![], body.to_string())).await;
    assert_eq!(result.err(), Some(RunnerError::Truncated));
    assert!(logs.contains("completion_tokens=0"), "{logs}");
}

#[tokio::test]
async fn a_finished_reply_logs_no_provider_line() {
    let proposal = json!({"summary": "ok", "findings": []}).to_string();
    let (result, logs) = logged_call((StatusCode::OK, vec![], completion("stop", &proposal))).await;
    assert!(result.is_ok());
    assert!(!logs.contains("provider reply not finished"), "{logs}");
}

#[test]
fn reasoning_effort_parses_its_three_values_and_refuses_others() {
    for (text, expected) in [
        ("low", ReasoningEffort::Low),
        ("medium", ReasoningEffort::Medium),
        ("high", ReasoningEffort::High),
    ] {
        let config: RunnerConfig = toml::from_str(&format!(
            "{}reasoning_effort = \"{text}\"\n",
            flatrate_toml("https://gateway.example.com/v1")
        ))
        .unwrap();
        let ProviderConfig::OpenaiCompatibleFlatrate(flat) = &config.provider else {
            panic!("flat rate expected");
        };
        assert_eq!(flat.reasoning_effort, Some(expected));
    }
    let refused: Result<RunnerConfig, _> = toml::from_str(&format!(
        "{}reasoning_effort = \"none\"\n",
        flatrate_toml("https://gateway.example.com/v1")
    ));
    assert!(refused.is_err());
    // Absent by default.
    let ProviderConfig::OpenaiCompatibleFlatrate(flat) =
        &flatrate_config("https://gateway.example.com/v1").provider
    else {
        panic!("flat rate expected");
    };
    assert_eq!(flat.reasoning_effort, None);
}

#[tokio::test]
async fn sends_reasoning_effort_only_when_configured() {
    for (effort, expected) in [
        (None, Value::Null),
        (Some(ReasoningEffort::Low), json!("low")),
        (Some(ReasoningEffort::Medium), json!("medium")),
        (Some(ReasoningEffort::High), json!("high")),
    ] {
        // Arrange
        let (base, script) =
            serve(vec![(StatusCode::OK, vec![], completion("stop", PROPOSAL))]).await;
        let flat = FlatrateConfig {
            base_url: base.clone(),
            max_output_tokens: 1_000,
            request_timeout_seconds: 5,
            reasoning_effort: effort,
        };
        let adapter =
            OpenAiCompatibleAdapter::loopback_config(&base, "test-model", &flat, "test-only-key");
        // Act
        adapter
            .infer(request(), CancellationToken::new())
            .await
            .unwrap();
        // Assert: the key is left out entirely when unset.
        let seen = script.seen.lock().unwrap();
        let body = &seen[0].1;
        assert_eq!(
            body.get("reasoning_effort").cloned().unwrap_or(Value::Null),
            expected
        );
        assert_eq!(
            body.as_object().unwrap().contains_key("reasoning_effort"),
            effort.is_some()
        );
    }
}

#[tokio::test]
async fn an_unfinished_reply_logs_its_reasoning_tokens() {
    for (details, expected) in [
        (
            json!({"reasoning_tokens": 31_500}),
            "reasoning_tokens=31500",
        ),
        (json!({}), "reasoning_tokens=0"),
        (Value::Null, "reasoning_tokens=0"),
    ] {
        let mut usage = json!({"prompt_tokens": 81, "completion_tokens": 32_000});
        if !details.is_null() {
            usage["completion_tokens_details"] = details;
        }
        let body = json!({
            "choices": [{"finish_reason": "length", "message": {"content": ""}}],
            "usage": usage
        });
        let (result, logs) = logged_call((StatusCode::OK, vec![], body.to_string())).await;
        assert_eq!(result.err(), Some(RunnerError::Truncated));
        let line = logs
            .lines()
            .find(|line| line.contains("provider reply not finished"))
            .unwrap_or_else(|| panic!("no line: {logs}"));
        assert!(line.contains("completion_tokens=32000"), "{line}");
        assert!(line.contains(expected), "{line}");
    }
}
