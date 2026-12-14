//! Strict offline configuration and environment-only credentials.

use std::path::{Path, PathBuf};

use reqwest::Url;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::error::RunnerError;
use super::types::Binding;

/// Settings of the metered `claude_cli` provider (the Claude Code CLI).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClaudeCliConfig {
    /// Absolute path of the `claude` executable.
    pub claude_binary: PathBuf,
    /// Exact `--version` output the executable must print.
    pub expected_claude_version: String,
    /// Consent to the in-flight budget overshoot of a metered provider.
    #[serde(default)]
    pub acknowledge_inflight_budget_overshoot: bool,
    /// Must stay false: no hard billing cap is available.
    #[serde(default)]
    pub require_hard_billing_cap: bool,
    /// Reservation of one invocation, in microdollars.
    #[serde(default = "default_invocation_microusd")]
    pub invocation_microusd: u64,
    /// Spending limit of one run, in microdollars.
    #[serde(default = "default_run_microusd")]
    pub run_microusd: u64,
    /// Observed token count at which a run stops.
    #[serde(default = "default_token_stop")]
    pub observed_token_stop: u64,
}

/// Settings of the `openai_compatible_flatrate` provider: an OpenAI-compatible
/// `chat/completions` endpoint billed at a flat rate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FlatrateConfig {
    /// Base URL ending before `/chat/completions`, e.g. `https://gateway.example.com/v1`.
    pub base_url: String,
    /// `max_tokens` of each request. Reasoning tokens count against it.
    #[serde(default = "default_max_output_tokens")]
    pub max_output_tokens: u32,
    /// Limit for one HTTP attempt, connection to last byte.
    #[serde(default = "default_request_timeout_seconds")]
    pub request_timeout_seconds: u64,
    /// `reasoning_effort` of each request, for a reasoning model whose
    /// thinking would otherwise use up `max_output_tokens`. Absent (the
    /// default) sends no such field, leaving the provider's own default.
    #[serde(default)]
    pub reasoning_effort: Option<ReasoningEffort>,
}

/// The OpenAI `reasoning_effort` values a flat-rate request may carry.
// `rename_all = "lowercase"` makes serde read and write `Low` as `"low"`,
// both in the TOML config and in the JSON request body.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReasoningEffort {
    /// Least reasoning.
    Low,
    /// The usual default of providers that support the field.
    Medium,
    /// Most reasoning.
    High,
}

/// The inference provider, chosen by `kind` in the `[provider]` table.
// `tag = "kind"` is serde's "internally tagged" form: the `kind` key picks
// the variant and the other keys fill it, like a discriminated union.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ProviderConfig {
    /// The Claude Code CLI, metered.
    ClaudeCli(ClaudeCliConfig),
    /// An OpenAI-compatible endpoint at a flat rate.
    OpenaiCompatibleFlatrate(FlatrateConfig),
}

impl ProviderConfig {
    /// The one environment variable holding this kind's provider key.
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(
            uninstrumented_fn,
            reason = "trivial accessor or conversion: returns or maps a value, a span would record nothing new"
        )
    )]
    pub fn key_variable(&self) -> &'static str {
        match self {
            Self::ClaudeCli(_) => "ANTHROPIC_API_KEY",
            Self::OpenaiCompatibleFlatrate(_) => "OKF_MAINTENANCE_PROVIDER_KEY",
        }
    }
}

/// Spending limits of a metered provider. Flat-rate providers have none.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MeteredLimits {
    /// Reservation of one invocation, in microdollars.
    pub invocation_microusd: u64,
    /// Spending limit of one run, in microdollars.
    pub run_microusd: u64,
    /// Observed token count at which a run stops.
    pub observed_token_stop: u64,
}

/// `[loop]` settings of `run-loop`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LoopSettings {
    /// Shortest idle wait between laps.
    #[serde(default = "default_idle_min_seconds")]
    pub idle_min_seconds: u64,
    /// Longest idle wait between laps.
    #[serde(default = "default_idle_max_seconds")]
    pub idle_max_seconds: u64,
}

impl Default for LoopSettings {
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(
            uninstrumented_fn,
            reason = "trivial accessor or conversion: returns or maps a value, a span would record nothing new"
        )
    )]
    fn default() -> Self {
        Self {
            idle_min_seconds: default_idle_min_seconds(),
            idle_max_seconds: default_idle_max_seconds(),
        }
    }
}

/// One catalog's runner configuration (`run-once`, `preflight`, one loop turn).
#[derive(Clone, Serialize, Deserialize)]
#[serde(try_from = "ConfigInput")]
pub struct RunnerConfig {
    pub endpoint: String,
    pub catalog: String,
    pub model: String,
    pub state_dir: PathBuf,
    pub allow_model_upload: bool,
    pub batch_size: u32,
    pub max_invocations: u32,
    pub max_run_seconds: u64,
    pub provider: ProviderConfig,
}

// The file as written. Both the legacy flat Claude keys and a [provider]
// table are accepted here; `resolve` refuses a file that mixes them.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ConfigInput {
    endpoint: String,
    #[serde(default)]
    catalog: Option<String>,
    model: String,
    state_dir: PathBuf,
    #[serde(default)]
    allow_model_upload: bool,
    #[serde(default = "default_batch")]
    batch_size: u32,
    #[serde(default)]
    max_invocations: Option<u32>,
    #[serde(default = "default_run_seconds")]
    max_run_seconds: u64,
    #[serde(default)]
    provider: Option<ProviderConfig>,
    // `loop` is a Rust keyword, so the field has another name in code.
    #[serde(default, rename = "loop")]
    loop_settings: Option<LoopSettings>,
    // Legacy flat claude_cli keys.
    #[serde(default)]
    claude_binary: Option<PathBuf>,
    #[serde(default)]
    expected_claude_version: Option<String>,
    #[serde(default)]
    acknowledge_inflight_budget_overshoot: Option<bool>,
    #[serde(default)]
    require_hard_billing_cap: Option<bool>,
    #[serde(default)]
    invocation_microusd: Option<u64>,
    #[serde(default)]
    run_microusd: Option<u64>,
    #[serde(default)]
    observed_token_stop: Option<u64>,
}

/// Why a config file was refused at parse time. Only for serde's
/// `try_from`; `load` maps every failure to `RunnerError::Config`.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct ConfigShapeError(&'static str);

#[cfg_attr(
    dylint_lib = "hyp_tracing",
    allow(
        uninstrumented_fn,
        reason = "trivial accessor or conversion: returns or maps a value, a span would record nothing new"
    )
)]
fn default_batch() -> u32 {
    10
}
#[cfg_attr(
    dylint_lib = "hyp_tracing",
    allow(
        uninstrumented_fn,
        reason = "trivial accessor or conversion: returns or maps a value, a span would record nothing new"
    )
)]
fn default_run_seconds() -> u64 {
    1_800
}
#[cfg_attr(
    dylint_lib = "hyp_tracing",
    allow(
        uninstrumented_fn,
        reason = "trivial accessor or conversion: returns or maps a value, a span would record nothing new"
    )
)]
fn default_invocation_microusd() -> u64 {
    100_000
}
#[cfg_attr(
    dylint_lib = "hyp_tracing",
    allow(
        uninstrumented_fn,
        reason = "trivial accessor or conversion: returns or maps a value, a span would record nothing new"
    )
)]
fn default_run_microusd() -> u64 {
    1_000_000
}
#[cfg_attr(
    dylint_lib = "hyp_tracing",
    allow(
        uninstrumented_fn,
        reason = "trivial accessor or conversion: returns or maps a value, a span would record nothing new"
    )
)]
fn default_token_stop() -> u64 {
    100_000
}

#[cfg_attr(
    dylint_lib = "hyp_tracing",
    allow(
        uninstrumented_fn,
        reason = "trivial accessor or conversion: returns or maps a value, a span would record nothing new"
    )
)]
fn default_max_output_tokens() -> u32 {
    16_000
}
#[cfg_attr(
    dylint_lib = "hyp_tracing",
    allow(
        uninstrumented_fn,
        reason = "trivial accessor or conversion: returns or maps a value, a span would record nothing new"
    )
)]
fn default_request_timeout_seconds() -> u64 {
    300
}
#[cfg_attr(
    dylint_lib = "hyp_tracing",
    allow(
        uninstrumented_fn,
        reason = "trivial accessor or conversion: returns or maps a value, a span would record nothing new"
    )
)]
fn default_idle_min_seconds() -> u64 {
    60
}
#[cfg_attr(
    dylint_lib = "hyp_tracing",
    allow(
        uninstrumented_fn,
        reason = "trivial accessor or conversion: returns or maps a value, a span would record nothing new"
    )
)]
fn default_idle_max_seconds() -> u64 {
    3_600
}

impl ConfigInput {
    // The parts shared by RunnerConfig and a later LoopConfig: the provider
    // (legacy or table) and the common keys, with `[loop]` returned for the
    // caller to accept or refuse.
    #[tracing::instrument(level = "trace", skip_all)]
    fn resolve(self) -> Result<(RunnerConfig, Option<LoopSettings>), ConfigShapeError> {
        let legacy = self.claude_binary.is_some()
            || self.expected_claude_version.is_some()
            || self.acknowledge_inflight_budget_overshoot.is_some()
            || self.require_hard_billing_cap.is_some()
            || self.invocation_microusd.is_some()
            || self.run_microusd.is_some()
            || self.observed_token_stop.is_some();
        let provider = match (self.provider, legacy) {
            (Some(_), true) => return Err(ConfigShapeError("mixed provider forms")),
            (Some(provider), false) => provider,
            (None, _) => ProviderConfig::ClaudeCli(ClaudeCliConfig {
                claude_binary: self
                    .claude_binary
                    .ok_or(ConfigShapeError("missing claude_binary"))?,
                expected_claude_version: self
                    .expected_claude_version
                    .ok_or(ConfigShapeError("missing expected_claude_version"))?,
                acknowledge_inflight_budget_overshoot: self
                    .acknowledge_inflight_budget_overshoot
                    .unwrap_or(false),
                require_hard_billing_cap: self.require_hard_billing_cap.unwrap_or(false),
                invocation_microusd: self
                    .invocation_microusd
                    .unwrap_or_else(default_invocation_microusd),
                run_microusd: self.run_microusd.unwrap_or_else(default_run_microusd),
                observed_token_stop: self.observed_token_stop.unwrap_or_else(default_token_stop),
            }),
        };
        Ok((
            RunnerConfig {
                endpoint: self.endpoint,
                catalog: self.catalog.unwrap_or_default(),
                model: self.model,
                state_dir: self.state_dir,
                allow_model_upload: self.allow_model_upload,
                batch_size: self.batch_size,
                // An omitted invocation limit follows the batch; an explicit
                // one is never silently clamped (validate refuses it instead).
                max_invocations: self.max_invocations.unwrap_or(10.min(self.batch_size)),
                max_run_seconds: self.max_run_seconds,
                provider,
            },
            self.loop_settings,
        ))
    }
}

impl TryFrom<ConfigInput> for RunnerConfig {
    type Error = ConfigShapeError;

    #[tracing::instrument(level = "trace", skip_all)]
    fn try_from(input: ConfigInput) -> Result<Self, Self::Error> {
        if input.catalog.is_none() {
            return Err(ConfigShapeError("missing catalog"));
        }
        match input.resolve()? {
            (_, Some(_)) => Err(ConfigShapeError("[loop] is for run-loop only")),
            (config, None) => Ok(config),
        }
    }
}

impl RunnerConfig {
    /// Read TOML without exposing parser errors (which can quote credentials).
    #[tracing::instrument(level = "debug", skip_all)]
    pub fn load(path: &Path) -> Result<Self, RunnerError> {
        let text = std::fs::read_to_string(path).map_err(|_| RunnerError::Io)?;
        let config: Self = toml::from_str(&text).map_err(|_| RunnerError::Config)?;
        config.validate()?;
        Ok(config)
    }

    /// Check static inputs only; valid offline configuration is not live consent.
    #[tracing::instrument(level = "debug", skip_all)]
    pub fn validate(&self) -> Result<(), RunnerError> {
        self.endpoint_url()?;
        if self.catalog.trim().is_empty()
            || self.model.trim().is_empty()
            || !self.state_dir.is_absolute()
            || !(1..=50).contains(&self.batch_size)
            || self.max_invocations == 0
            || self.max_invocations > self.batch_size
            || self.max_invocations > 50
            || !(1..=3_000).contains(&self.max_run_seconds)
        {
            return Err(RunnerError::Config);
        }
        match &self.provider {
            ProviderConfig::ClaudeCli(claude) => {
                if claude.expected_claude_version.trim().is_empty()
                    || !claude.claude_binary.is_absolute()
                    || claude.require_hard_billing_cap
                    || claude.invocation_microusd == 0
                    || claude.run_microusd == 0
                    || claude.invocation_microusd > claude.run_microusd
                    || claude.observed_token_stop == 0
                {
                    return Err(RunnerError::Config);
                }
            }
            ProviderConfig::OpenaiCompatibleFlatrate(flat) => {
                provider_url(&flat.base_url)?;
                if flat.max_output_tokens == 0
                    || !(1..=1_800).contains(&flat.request_timeout_seconds)
                {
                    return Err(RunnerError::Config);
                }
            }
        }
        Ok(())
    }

    /// Required before any live operation. Every provider needs upload
    /// consent; a metered provider also needs the overshoot acknowledgement.
    #[tracing::instrument(level = "debug", skip_all)]
    pub fn validate_consent(&self) -> Result<(), RunnerError> {
        self.validate()?;
        let acknowledged = match &self.provider {
            ProviderConfig::ClaudeCli(claude) => claude.acknowledge_inflight_budget_overshoot,
            ProviderConfig::OpenaiCompatibleFlatrate(_) => true,
        };
        if !self.allow_model_upload || !acknowledged {
            return Err(RunnerError::Config);
        }
        Ok(())
    }

    /// The Claude CLI settings, when that is the provider.
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(
            uninstrumented_fn,
            reason = "trivial accessor or conversion: returns or maps a value, a span would record nothing new"
        )
    )]
    pub fn claude(&self) -> Option<&ClaudeCliConfig> {
        match &self.provider {
            ProviderConfig::ClaudeCli(claude) => Some(claude),
            ProviderConfig::OpenaiCompatibleFlatrate(_) => None,
        }
    }

    /// Mutable Claude CLI settings, so tests can vary one knob of a fixture.
    #[cfg(test)]
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(
            uninstrumented_fn,
            reason = "trivial accessor or conversion: returns or maps a value, a span would record nothing new"
        )
    )]
    pub(crate) fn claude_mut(&mut self) -> &mut ClaudeCliConfig {
        match &mut self.provider {
            ProviderConfig::ClaudeCli(claude) => claude,
            ProviderConfig::OpenaiCompatibleFlatrate(_) => panic!("claude_cli expected"),
        }
    }

    /// Spending limits, or `None` for a flat-rate provider.
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(
            uninstrumented_fn,
            reason = "trivial accessor or conversion: returns or maps a value, a span would record nothing new"
        )
    )]
    pub fn metered(&self) -> Option<MeteredLimits> {
        self.claude().map(|claude| MeteredLimits {
            invocation_microusd: claude.invocation_microusd,
            run_microusd: claude.run_microusd,
            observed_token_stop: claude.observed_token_stop,
        })
    }

    /// Bind local state to the entire endpoint, catalog and credential identity.
    #[tracing::instrument(level = "debug", skip_all)]
    pub fn binding(&self, token: &str) -> Result<Binding, RunnerError> {
        self.validate()?;
        if token.trim().is_empty() {
            return Err(RunnerError::Config);
        }
        let url = self.endpoint_url()?;
        let digest = Sha256::digest(token.as_bytes());
        Ok(Binding {
            origin: url.origin().ascii_serialization(),
            endpoint: url.to_string(),
            catalog: self.catalog.clone(),
            credential_sha256: digest.iter().map(|byte| format!("{byte:02x}")).collect(),
        })
    }

    #[tracing::instrument(level = "trace", skip_all)]
    fn endpoint_url(&self) -> Result<Url, RunnerError> {
        parse_endpoint(&self.endpoint)
    }
}

/// Parse the server's MCP endpoint: HTTPS, a host, no credentials, no
/// fragment. Every production connection, catalog-bound or directory, goes
/// through this, so a bearer key is never sent over plain HTTP.
///
/// # Arguments
/// * `value` - the endpoint as written.
///
/// # Errors
/// `RunnerError::Config` for anything that is not such a URL.
#[tracing::instrument(level = "trace", skip_all)]
pub(crate) fn parse_endpoint(value: &str) -> Result<Url, RunnerError> {
    let url = Url::parse(value).map_err(|_| RunnerError::Config)?;
    if url.scheme() != "https"
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
    {
        return Err(RunnerError::Config);
    }
    Ok(url)
}

/// Parse a provider base URL: HTTPS, a host, no credentials, query or fragment.
#[tracing::instrument(level = "trace", skip_all)]
pub(crate) fn provider_url(value: &str) -> Result<Url, RunnerError> {
    let url = Url::parse(value).map_err(|_| RunnerError::Config)?;
    if url.scheme() != "https"
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(RunnerError::Config);
    }
    Ok(url)
}

/// `run-loop` configuration: the shared runner settings without a catalog,
/// plus `[loop]`. Each turn gets a `RunnerConfig` from `for_catalog`.
#[derive(Clone)]
pub struct LoopConfig {
    // A RunnerConfig whose `catalog` is empty and `state_dir` is the loop's
    // root. Private, and never validated or used directly.
    template: RunnerConfig,
    settings: LoopSettings,
}

impl LoopConfig {
    /// Read and check a `run-loop` config. Refuses a `catalog` key, a metered
    /// provider and bad `[loop]` values. Parser errors are never exposed.
    #[tracing::instrument(level = "debug", skip_all)]
    pub fn load(path: &Path) -> Result<Self, RunnerError> {
        let text = std::fs::read_to_string(path).map_err(|_| RunnerError::Io)?;
        let input: ConfigInput = toml::from_str(&text).map_err(|_| RunnerError::Config)?;
        // run-loop discovers its catalogs.
        if input.catalog.is_some() {
            return Err(RunnerError::Config);
        }
        let (template, settings) = input.resolve().map_err(|_| RunnerError::Config)?;
        let config = Self {
            template,
            settings: settings.unwrap_or_default(),
        };
        if config.template.metered().is_some()
            || config.settings.idle_min_seconds == 0
            || config.settings.idle_max_seconds < config.settings.idle_min_seconds
        {
            return Err(RunnerError::Config);
        }
        // Validate everything else through a real turn config.
        config.for_catalog("validation", &config.template.state_dir)?;
        Ok(config)
    }

    /// The `[loop]` settings.
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(
            uninstrumented_fn,
            reason = "trivial accessor or conversion: returns or maps a value, a span would record nothing new"
        )
    )]
    pub fn settings(&self) -> LoopSettings {
        self.settings
    }

    /// The loop's state root (the configured `state_dir`).
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(
            uninstrumented_fn,
            reason = "trivial accessor or conversion: returns or maps a value, a span would record nothing new"
        )
    )]
    pub fn state_dir(&self) -> &Path {
        &self.template.state_dir
    }

    /// The provider, for `Secrets::from_env`.
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(
            uninstrumented_fn,
            reason = "trivial accessor or conversion: returns or maps a value, a span would record nothing new"
        )
    )]
    pub fn provider(&self) -> &ProviderConfig {
        &self.template.provider
    }

    /// The MCP endpoint, for the directory connection.
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(
            uninstrumented_fn,
            reason = "trivial accessor or conversion: returns or maps a value, a span would record nothing new"
        )
    )]
    pub fn endpoint(&self) -> &str {
        &self.template.endpoint
    }

    /// One turn's validated config: this catalog, journaled in `journal_dir`.
    #[tracing::instrument(level = "debug", skip_all)]
    pub fn for_catalog(
        &self,
        catalog: &str,
        journal_dir: &Path,
    ) -> Result<RunnerConfig, RunnerError> {
        let mut config = self.template.clone();
        config.catalog = catalog.to_owned();
        config.state_dir = journal_dir.to_owned();
        config.validate()?;
        Ok(config)
    }
}

/// Credentials are never deserialized, formatted or embedded in errors.
///
/// ```compile_fail
/// use okf_mcp::investigator::config::Secrets;
/// fn log_secret(secret: Secrets) { println!("{secret:?}"); }
/// ```
/// ```compile_fail
/// use okf_mcp::investigator::config::Secrets;
/// fn log_secret(secret: Secrets) { println!("{secret}"); }
/// ```
pub struct Secrets {
    token: String,
    provider_key: String,
}

impl Secrets {
    /// Load the runner token and exactly the provider key `provider` names.
    /// Another kind's variable is never read.
    #[tracing::instrument(level = "debug", skip_all)]
    pub fn from_env(provider: &ProviderConfig) -> Result<Self, RunnerError> {
        #[tracing::instrument(level = "trace", skip_all)]
        fn required(name: &str) -> Result<String, RunnerError> {
            let value = std::env::var(name).map_err(|_| RunnerError::Config)?;
            if value.trim().is_empty() {
                return Err(RunnerError::Config);
            }
            Ok(value)
        }
        Ok(Self {
            token: required("OKF_MAINTENANCE_TOKEN")?,
            provider_key: required(provider.key_variable())?,
        })
    }

    /// Test-only: a credential built without reading the environment.
    #[cfg(test)]
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(
            uninstrumented_fn,
            reason = "test-only constructor: a span would record nothing new"
        )
    )]
    pub(crate) fn for_test(token: &str) -> Self {
        Self {
            token: token.into(),
            provider_key: String::new(),
        }
    }

    /// Test-only: the same secrets with a provider key, for adapter tests.
    #[cfg(test)]
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(
            uninstrumented_fn,
            reason = "test-only constructor: a span would record nothing new"
        )
    )]
    pub(crate) fn with_provider_key(mut self, provider_key: &str) -> Self {
        self.provider_key = provider_key.into();
        self
    }

    /// Explicit access for authenticated transport; never log this value.
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(
            uninstrumented_fn,
            reason = "trivial accessor or conversion: returns or maps a value, a span would record nothing new"
        )
    )]
    pub fn token(&self) -> &str {
        &self.token
    }

    /// Explicit access for the provider request; never log this value.
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(
            uninstrumented_fn,
            reason = "trivial accessor or conversion: returns or maps a value, a span would record nothing new"
        )
    )]
    pub fn provider_key(&self) -> &str {
        &self.provider_key
    }
}
