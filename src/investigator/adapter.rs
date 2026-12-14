//! The inference adapter for the configured provider kind.

use std::time::Duration;

use tokio_util::sync::CancellationToken;

use super::{
    claude::{ClaudeAdapter, Inference},
    config::{ProviderConfig, RunnerConfig, Secrets},
    error::RunnerError,
    openai::OpenAiCompatibleAdapter,
    types::{ModelRequest, ModelResult},
};

/// One of the supported adapters. An enum rather than `Box<dyn Inference>`
/// because `Inference::infer` returns `impl Future`, which a trait object
/// cannot hold.
pub enum ProviderAdapter {
    /// `claude_cli`: the pinned Claude Code binary, metered.
    Claude(ClaudeAdapter),
    /// `openai_compatible_flatrate`.
    Flatrate(OpenAiCompatibleAdapter),
}

impl ProviderAdapter {
    /// Build the adapter `config.provider` names. The other kind's adapter is
    /// never constructed and its credential never read.
    ///
    /// # Errors
    /// `Config`, as the chosen adapter's constructor.
    #[tracing::instrument(level = "debug", skip_all)]
    pub fn new(config: &RunnerConfig, secrets: &Secrets) -> Result<Self, RunnerError> {
        Ok(match &config.provider {
            ProviderConfig::ClaudeCli(_) => Self::Claude(ClaudeAdapter::new(config, secrets)?),
            ProviderConfig::OpenaiCompatibleFlatrate(_) => {
                Self::Flatrate(OpenAiCompatibleAdapter::new(config, secrets)?)
            }
        })
    }
}

impl Inference for ProviderAdapter {
    #[tracing::instrument(level = "trace", skip_all)]
    async fn infer(
        &self,
        request: ModelRequest,
        cancel: CancellationToken,
    ) -> Result<ModelResult, RunnerError> {
        match self {
            Self::Claude(adapter) => adapter.infer(request, cancel).await,
            Self::Flatrate(adapter) => adapter.infer(request, cancel).await,
        }
    }

    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(
            uninstrumented_fn,
            reason = "trivial accessor or conversion: returns or maps a value, a span would record nothing new"
        )
    )]
    fn deadline(&self) -> Duration {
        match self {
            Self::Claude(adapter) => adapter.deadline(),
            Self::Flatrate(adapter) => adapter.deadline(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flatrate() -> RunnerConfig {
        toml::from_str(
            r#"
            endpoint = "https://example.com/mcp"
            catalog = "c"
            model = "m"
            state_dir = "/tmp/m"
            allow_model_upload = true
            [provider]
            kind = "openai_compatible_flatrate"
            base_url = "https://gateway.example.com/v1"
            "#,
        )
        .unwrap()
    }

    /// A Claude config whose binary is any existing file (this test binary).
    fn claude(binary: &str) -> RunnerConfig {
        toml::from_str(&format!(
            r#"
            endpoint = "https://example.com/mcp"
            catalog = "c"
            model = "m"
            state_dir = "/tmp/m"
            allow_model_upload = true
            [provider]
            kind = "claude_cli"
            claude_binary = "{binary}"
            expected_claude_version = "1.0.0"
            acknowledge_inflight_budget_overshoot = true
            "#
        ))
        .unwrap()
    }

    fn secrets() -> Secrets {
        Secrets::for_test("t").with_provider_key("k")
    }

    #[test]
    fn a_wrong_kind_never_builds_the_other_adapter() {
        // Flat-rate: no Claude binary exists or is looked for.
        let flat = flatrate();
        assert!(matches!(
            ProviderAdapter::new(&flat, &secrets()),
            Ok(ProviderAdapter::Flatrate(_))
        ));
        // Claude: the flat-rate adapter is not consulted.
        let exe = std::env::current_exe().unwrap();
        let metered = claude(exe.to_str().unwrap());
        assert!(matches!(
            ProviderAdapter::new(&metered, &secrets()),
            Ok(ProviderAdapter::Claude(_))
        ));
        // Each constructor refuses the other kind outright.
        assert_eq!(
            ClaudeAdapter::new(&flat, &secrets()).err(),
            Some(RunnerError::Config)
        );
        assert_eq!(
            OpenAiCompatibleAdapter::new(&metered, &secrets()).err(),
            Some(RunnerError::Config)
        );
    }

    #[test]
    fn the_chosen_kind_alone_decides_which_key_is_checked() {
        // A flat-rate config with a missing Claude binary still builds, and a
        // bad key fails only through the flat-rate adapter.
        assert_eq!(
            ProviderAdapter::new(&flatrate(), &Secrets::for_test("t").with_provider_key(" "))
                .err(),
            Some(RunnerError::Config)
        );
        let missing = claude("/nonexistent/claude");
        assert_eq!(
            ProviderAdapter::new(&missing, &secrets()).err(),
            Some(RunnerError::Config)
        );
    }

    #[test]
    fn deadline_follows_the_chosen_adapter() {
        let flat = ProviderAdapter::new(&flatrate(), &secrets()).unwrap();
        let ProviderAdapter::Flatrate(inner) = &flat else {
            panic!("flat-rate config must build the flat-rate adapter");
        };
        assert_eq!(flat.deadline(), inner.deadline());
        let exe = std::env::current_exe().unwrap();
        let metered =
            ProviderAdapter::new(&claude(exe.to_str().unwrap()), &secrets()).unwrap();
        let ProviderAdapter::Claude(inner) = &metered else {
            panic!("claude config must build the claude adapter");
        };
        assert_eq!(metered.deadline(), inner.deadline());
    }
}
