//! OpenAI-compatible `chat/completions` inference for flat-rate providers.
//!
//! One HTTPS request per item, strict `json_schema` output, a capped reply,
//! no redirects and a bounded retry on 429 and 5xx. Reply bodies, prompts and
//! the key never reach an error or a log line; a reply that stops before
//! `stop` logs only a fixed finish-reason code and its output- and
//! reasoning-token counts.

use std::time::Duration;

use reqwest::{header::RETRY_AFTER, StatusCode, Url};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use super::{
    claude::{Inference, INFERENCE_LOCK},
    config::{
        provider_url, FlatrateConfig, ProviderConfig, ReasoningEffort, RunnerConfig, Secrets,
    },
    error::RunnerError,
    proposal::{decode_proposal, proposal_schema},
    types::{ModelRequest, ModelResult, ModelUsage},
};

/// Target of the warn line for a reply that did not finish with `stop`. Its
/// fields are a fixed finish-reason code and a token count, never provider
/// text, so the runner's fixed log filter passes it.
pub const PROVIDER_LOG_TARGET: &str = "okf_maintenance::provider";

/// Largest reply body read, in bytes; one byte more is `ProviderReply`.
pub(crate) const BODY_CAP: usize = 1_048_576;
const PROMPT_CAP: usize = 131_072;
const ATTEMPTS: u32 = 3;
const RETRY_AFTER_CAP: Duration = Duration::from_secs(60);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// A flat-rate OpenAI-compatible provider. Deliberately not `Debug`: it holds the key.
pub struct OpenAiCompatibleAdapter {
    client: reqwest::Client,
    url: Url,
    model: String,
    max_output_tokens: u32,
    reasoning_effort: Option<ReasoningEffort>,
    request_timeout: Duration,
    key: String,
}

enum Attempt {
    Done(Vec<u8>),
    Retry(Option<Duration>),
    Fail(RunnerError),
}

impl OpenAiCompatibleAdapter {
    /// Build from a consented flat-rate config and its provider key.
    ///
    /// # Errors
    /// `Config` when consent is missing, the kind is not
    /// `openai_compatible_flatrate`, the URL is not HTTPS or the key is empty.
    #[tracing::instrument(level = "debug", skip_all)]
    pub fn new(config: &RunnerConfig, secrets: &Secrets) -> Result<Self, RunnerError> {
        config.validate_consent()?;
        let ProviderConfig::OpenaiCompatibleFlatrate(flat) = &config.provider else {
            return Err(RunnerError::Config);
        };
        let key = secrets.provider_key();
        if key.trim().is_empty() || key.contains(['\0', '\r', '\n']) {
            return Err(RunnerError::Config);
        }
        Self::build(provider_url(&flat.base_url)?, &config.model, flat, key)
    }

    /// Test-only constructor for a plain-HTTP loopback server.
    #[cfg(test)]
    pub(crate) fn loopback(
        base: &str,
        model: &str,
        max_output_tokens: u32,
        timeout_seconds: u64,
        key: &str,
    ) -> Self {
        let flat = FlatrateConfig {
            base_url: base.to_owned(),
            max_output_tokens,
            request_timeout_seconds: timeout_seconds,
            reasoning_effort: None,
        };
        Self::loopback_config(base, model, &flat, key)
    }

    /// Test-only constructor for a plain-HTTP loopback server, from a full
    /// flat-rate config (its `base_url` is ignored in favour of `base`).
    #[cfg(test)]
    pub(crate) fn loopback_config(
        base: &str,
        model: &str,
        flat: &FlatrateConfig,
        key: &str,
    ) -> Self {
        Self::build(Url::parse(base).expect("loopback URL"), model, flat, key)
            .expect("loopback adapter")
    }

    #[tracing::instrument(level = "trace", skip_all)]
    fn build(
        base: Url,
        model: &str,
        flat: &FlatrateConfig,
        key: &str,
    ) -> Result<Self, RunnerError> {
        let request_timeout = Duration::from_secs(flat.request_timeout_seconds);
        // Same TLS backend and no-redirect, no-proxy, no-retry policy as the MCP client.
        let client = reqwest::Client::builder()
            .tls_backend_rustls()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .retry(reqwest::retry::never())
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(request_timeout)
            .build()
            .map_err(|_| RunnerError::Config)?;
        let url = Url::parse(&format!(
            "{}/chat/completions",
            base.as_str().trim_end_matches('/')
        ))
        .map_err(|_| RunnerError::Config)?;
        Ok(Self {
            client,
            url,
            model: model.to_owned(),
            max_output_tokens: flat.max_output_tokens,
            reasoning_effort: flat.reasoning_effort,
            request_timeout,
            key: key.to_owned(),
        })
    }

    #[tracing::instrument(level = "trace", skip_all)]
    async fn attempt(&self, body: &Value) -> Attempt {
        let response = match self
            .client
            .post(self.url.clone())
            .bearer_auth(&self.key)
            .json(body)
            .send()
            .await
        {
            Ok(response) => response,
            Err(_) => return Attempt::Fail(RunnerError::ProviderHttp),
        };
        let status = response.status();
        if status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error() {
            let after = response
                .headers()
                .get(RETRY_AFTER)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.trim().parse::<u64>().ok())
                .map(Duration::from_secs);
            return Attempt::Retry(after);
        }
        if status != StatusCode::OK {
            return Attempt::Fail(RunnerError::ProviderHttp);
        }
        match read_capped(response).await {
            Ok(bytes) => Attempt::Done(bytes),
            Err(error) => Attempt::Fail(error),
        }
    }
}

impl Inference for OpenAiCompatibleAdapter {
    #[tracing::instrument(level = "trace", skip_all)]
    async fn infer(
        &self,
        request: ModelRequest,
        cancel: CancellationToken,
    ) -> Result<ModelResult, RunnerError> {
        if request.model != self.model
            || request.budget_usd.is_some()
            || request.prompt.len() > PROMPT_CAP
        {
            return Err(RunnerError::Config);
        }
        // One call in flight per process, whatever the provider allows.
        let _guard = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(RunnerError::Cancelled),
            guard = INFERENCE_LOCK.lock() => guard,
        };
        let mut body = json!({
            "model": self.model,
            "max_tokens": self.max_output_tokens,
            "messages": [{"role": "user", "content": request.prompt}],
            "response_format": {
                "type": "json_schema",
                "json_schema": {"name": "proposal", "strict": true, "schema": proposal_schema()},
            },
        });
        if let Some(effort) = self.reasoning_effort {
            body["reasoning_effort"] = json!(effort);
        }
        for attempt in 0..ATTEMPTS {
            let outcome = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(RunnerError::Cancelled),
                outcome = self.attempt(&body) => outcome,
            };
            match outcome {
                Attempt::Done(bytes) => return parse_completion(&bytes),
                Attempt::Fail(error) => return Err(error),
                Attempt::Retry(_) if attempt + 1 == ATTEMPTS => {
                    return Err(RunnerError::ProviderBusy)
                }
                Attempt::Retry(after) => {
                    // 2 s, then 4 s, unless the provider names a wait.
                    let wait = after
                        .unwrap_or(Duration::from_secs(2 << attempt))
                        .min(RETRY_AFTER_CAP);
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => return Err(RunnerError::Cancelled),
                        _ = tokio::time::sleep(wait) => {}
                    }
                }
            }
        }
        Err(RunnerError::ProviderBusy)
    }

    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(
            uninstrumented_fn,
            reason = "trivial accessor or conversion: returns or maps a value, a span would record nothing new"
        )
    )]
    fn deadline(&self) -> Duration {
        // Every attempt, both capped waits, and a margin for scheduling.
        self.request_timeout * ATTEMPTS + RETRY_AFTER_CAP * (ATTEMPTS - 1) + Duration::from_secs(10)
    }
}

#[tracing::instrument(level = "trace", skip_all)]
async fn read_capped(mut response: reqwest::Response) -> Result<Vec<u8>, RunnerError> {
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| RunnerError::ProviderHttp)?
    {
        if bytes.len() + chunk.len() > BODY_CAP {
            return Err(RunnerError::ProviderReply);
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

// Only the fields the runner reads; others are ignored, not refused, since
// providers add their own.
#[derive(Deserialize)]
struct Completion {
    choices: Vec<Choice>,
    #[serde(default)]
    usage: Option<Usage>,
}
#[derive(Deserialize)]
struct Choice {
    finish_reason: Option<String>,
    message: Message,
}
#[derive(Deserialize)]
struct Message {
    content: Option<String>,
}
#[derive(Deserialize, Default)]
struct Usage {
    #[serde(default)]
    prompt_tokens: u64,
    #[serde(default)]
    completion_tokens: u64,
    #[serde(default)]
    prompt_tokens_details: Option<PromptDetails>,
    #[serde(default)]
    completion_tokens_details: Option<CompletionDetails>,
}
#[derive(Deserialize, Default)]
struct CompletionDetails {
    #[serde(default)]
    reasoning_tokens: Option<u64>,
}
#[derive(Deserialize, Default)]
struct PromptDetails {
    #[serde(default)]
    cached_tokens: Option<u64>,
    #[serde(default)]
    created_cache_tokens: Option<u64>,
}

/// Maps a provider's `finish_reason` other than `stop` to a fixed code, so the
/// log never carries provider text: the common OpenAI values pass through,
/// anything else is `other`, and an absent or null value is `missing`.
#[cfg_attr(
    dylint_lib = "hyp_tracing",
    allow(
        uninstrumented_fn,
        reason = "trivial accessor or conversion: returns or maps a value, a span would record nothing new"
    )
)]
fn finish_code(finish_reason: Option<&str>) -> &'static str {
    match finish_reason {
        Some("length") => "length",
        Some("content_filter") => "content_filter",
        Some("tool_calls") => "tool_calls",
        Some("function_call") => "function_call",
        Some(_) => "other",
        None => "missing",
    }
}

#[tracing::instrument(level = "trace", skip_all)]
fn parse_completion(bytes: &[u8]) -> Result<ModelResult, RunnerError> {
    let completion: Completion =
        serde_json::from_slice(bytes).map_err(|_| RunnerError::ProviderReply)?;
    let choice = completion
        .choices
        .into_iter()
        .next()
        .ok_or(RunnerError::ProviderReply)?;
    // `choices` was moved out above; `usage` is a separate field, so Rust still
    // lets us take it (a partial move).
    let usage = completion.usage.unwrap_or_default();
    if choice.finish_reason.as_deref() != Some("stop") {
        tracing::warn!(
            target: PROVIDER_LOG_TARGET,
            finish_reason = finish_code(choice.finish_reason.as_deref()),
            completion_tokens = usage.completion_tokens,
            reasoning_tokens = usage
                .completion_tokens_details
                .as_ref()
                .and_then(|details| details.reasoning_tokens)
                .unwrap_or(0),
            "provider reply not finished"
        );
        return Err(RunnerError::Truncated);
    }
    let content = choice.message.content.ok_or(RunnerError::ProviderReply)?;
    let proposal = decode_proposal(content.as_bytes())?;
    let details = usage.prompt_tokens_details.unwrap_or_default();
    let cache_creation = details.created_cache_tokens.unwrap_or(0);
    let cache_read = details.cached_tokens.unwrap_or(0);
    Ok(ModelResult {
        proposal,
        usage: ModelUsage {
            // OpenAI's `prompt_tokens` already includes the cached subsets, while the
            // supervisor totals input + output + cache_creation + cache_read, so only
            // the uncached remainder is `input`. Saturating: a provider that reports
            // more cached than prompt tokens must not underflow.
            input: usage
                .prompt_tokens
                .saturating_sub(cache_creation)
                .saturating_sub(cache_read),
            output: usage.completion_tokens,
            cache_creation,
            cache_read,
            cost_microusd: 0,
        },
    })
}

#[cfg(all(test, target_os = "linux"))]
#[path = "openai_tests.rs"]
mod tests;
