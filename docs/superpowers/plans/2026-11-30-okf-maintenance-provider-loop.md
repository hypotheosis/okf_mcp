# Maintenance provider kinds and run-loop Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Add an `openai_compatible_flatrate` inference provider beside `claude_cli`, a billing policy per provider kind, and an operator-wide `okf-maintenance run-loop` that goes round-robin through every catalog with one journal per catalog.

**Architecture:** The provider kind lives in a `[provider]` table of the runner config and decides both the `Inference` adapter and the billing policy (metered or flat rate). `run_once` stays the unit of work; a new `runloop` module calls it once per catalog per lap, with per-catalog journals under `state_dir/catalogs/<sha256>/`, a cursor file, and idle backoff. Catalogs come from the server's `list_catalogs` tool, added as a tenth allowed tool.

**Tech Stack:** Rust 2021, tokio, reqwest 0.13 (rustls, json), serde/toml, rmcp, sha2, tempfile; axum for the fake HTTP server in adapter tests.

**Spec:** `docs/superpowers/specs/2026-11-30-okf-maintenance-provider-loop-design.md`.

---

## Rules for every task

- Read `AGENTS.md` and `.claude/CLAUDE.md` first. Run gates only through `tools/agentic/gate.sh`: `tools/agentic/gate.sh narrow <cargo test args>` while iterating, then `tools/agentic/gate.sh fmt` and `tools/agentic/gate.sh lint` before each commit. Run `tools/agentic/gate.sh test` once at the end of Tasks 5, 8 and 11.
- Every new function gets `#[tracing::instrument(level = "debug" | "trace", skip_all)]`, or the crate's `#[cfg_attr(dylint_lib = "hyp_tracing", allow(uninstrumented_fn, reason = "..."))]` for trivial accessors, matching the surrounding code. The dylint lints fail otherwise.
- Every public item has a doc comment. Add short comments on Rust-specific idioms (the user reads Python more easily than Rust).
- No `.unwrap()` outside tests. No provider text, prompt, response body or key in any error, log line or journal field.
- No real hostnames, domains, registries or personal names in code, tests, docs or commit messages: use `example.com` / `example.internal`.
- No test calls a real provider or a real server.
- Commit messages end with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`.
- One changelog entry per task: `changelog/<UTC ts>-m22-task-<NN>-<slug>.md`, with the timestamp from `date -u +%Y-%m-%dT%H-%M-%SZ`.
- Integration tests live in the single `it` test binary (`tests/it.rs` includes `tests/investigator.rs` and `tests/investigator_cli.rs` as modules), so filter them as `--test it investigator::...`.
- Loopback network tests bound every wait with `crate::test_net::bounded` and use `crate::test_net::Refused` for a refusing address (lessons.md: every wait has a timeout).
- The code in this plan has not been compiled. If an implementation has to differ, fix this plan in the same PR (inline, or with a dated `> **Corrected (issue #N).**` note), then grep later tasks for the changed symbol.

## Decisions taken while planning (2026-11-30)

- Scope is operator-wide over every catalog the key reaches; catalog owners keep the opt-out (`maintenance` defaults to on).
- `claude_cli` stays; the new kind is `openai_compatible_flatrate`, leaving room for a future `openai_compatible_metered`.
- The loop wraps `run_once` (one `run_once` per catalog turn) rather than a new scheduler.
- A flat-rate invocation reserves 0 microdollars, and the journal's "reservation strictly increases" rule is dropped, rather than reserving a nominal 1 microdollar.
- A catalog named in `list_catalogs`' `unavailable` (its store is down) is skipped for that lap only, even when it has an unfinished journal; it is never set aside.

## Verified facts the code relies on

Checked against `origin/main` at a68a0999 and the registry sources.

- reqwest 0.13.5: `ClientBuilder::tls_backend_rustls` (`src/async_impl/client.rs:2170`), `ClientBuilder::retry` (`client.rs:1411`), `retry::never` (`src/retry.rs:88`), `Response::chunk` (`src/async_impl/response.rs:310`). The MCP client already builds this way (`src/investigator/client.rs:83-86`).
- tokio `test-util` is a dev-dependency, so `#[tokio::test(start_paused = true)]` works (`Cargo.toml:268-270`).
- The process-wide inference lock is `pub(crate) static INFERENCE_LOCK` (`src/investigator/claude.rs`, renamed from `PROCESS_LOCK` by Task 6), taken in the child-run helper.
- The journal refuses `accounting_known` while any work is unresolved (`src/investigator/journal.rs:317`); `unresolved` is at `journal.rs:169` and `follows` at `journal.rs:442`. A flat-rate failure sets `usage = Some(zero)`, so the item is resolved. `validate` allows `SubmissionPending` only with the matching pending Submit (`journal.rs:428-435`) and requires a proposal in `ProposalReady` (`journal.rs:355`), so Task 5 records a failed call as `ProposalReady` with no proposal and relaxes that arm for failed-call codes only.
- `list_catalogs` returns `catalogs`, `next`, `selection`, `write_target`, `selection_error` and, since #1312's base, `unavailable` (ids of catalogs on the page whose store could not be reached) (`src/mcp/catalogs.rs:80-97`).
- `crate::test_net::{Refused, bounded}` exist for loopback tests (`src/test_net.rs:37-66`).

## Task dependencies

```
T1 -> T4, T5, T6, T10
T2 -> T3, T4, T6, T8
T4 -> T5, T6
T6 -> T7
T3, T8 -> T10
T9 -> T10
T5, T7, T8, T9, T10 -> T11
T1..T11 -> T12
```

T1, T2 and T9 have no dependencies and can start at once. T2 and T4 both edit `config.rs`/`supervisor.rs`, and T4 and T9 both edit `journal.rs`: expect conflicts there and keep both sides.

## File map

| File | Change |
|---|---|
| `src/investigator/error.rs` | New variants `ProviderHttp`, `ProviderBusy`, `Truncated`, `ProviderReply` |
| `src/investigator/config.rs` | `ProviderConfig`, `ClaudeCliConfig`, `FlatrateConfig`, `LoopSettings`, `LoopConfig`, `MeteredLimits`; legacy flat form; `Secrets` by kind |
| `src/investigator/journal.rs` | New failure codes valid; flat-rate invocation may reserve 0; helpers made visible to `loop_state.rs` |
| `src/investigator/loop_state.rs` (new) | Loop lock, legacy-journal refusal, `catalogs/` dir, cursor, unresolved catalogs |
| `src/investigator/claude.rs` | `Inference::deadline`; shared `INFERENCE_LOCK`; reads Claude settings from `ProviderConfig`; preflight is a no-op for other kinds |
| `src/investigator/openai.rs` (new) | `OpenAiCompatibleAdapter` |
| `src/investigator/adapter.rs` (new) | `ProviderAdapter` enum that picks the adapter for the configured kind |
| `src/investigator/supervisor.rs` | Billing policy, per-item provider failures, child deadline from the adapter |
| `src/investigator/types.rs` | `ModelRequest.budget_usd: Option<String>`; `AllowedTool::ListCatalogs`; `ModelUsage: Default` |
| `src/investigator/contract.rs` + `contract_tools.json` | Tenth tool `list_catalogs`; no catalog injection for it |
| `src/investigator/client.rs` | Directory connection (no catalog) and `list_catalogs` paging |
| `src/investigator/runloop.rs` (new) | The loop controller, generic over a `Turns` trait |
| `src/investigator/mod.rs` | Declare the new modules |
| `src/bin/okf-maintenance.rs` | Adapter by kind; `run-loop` subcommand; loop log target |
| `examples/maintenance/config-flatrate.toml` (new), docs, `changelog/` | Documentation |

---

### Task 1: New runner error codes

**Files:**
- Modify: `src/investigator/error.rs`
- Modify: `src/investigator/journal.rs` (`valid_failure`, ~line 132)
- Modify: `src/investigator/supervisor.rs` (`failure_kind` ~line 1093, `kind` ~line 1120)
- Test: `src/investigator/supervisor.rs` test module is in `supervisor_tests.rs`; add a unit test at the bottom of `src/investigator/error.rs`

- [ ] **Step 1: Write the failing test** at the end of `src/investigator/error.rs`:

```rust
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_failures_are_runtime_failures() {
        for error in [
            RunnerError::ProviderHttp,
            RunnerError::ProviderBusy,
            RunnerError::Truncated,
            RunnerError::ProviderReply,
        ] {
            assert_eq!(error.exit_code(), 4);
            // Display text is fixed and never carries provider text.
            assert!(error.to_string().starts_with("runner "));
        }
    }
}
```

- [ ] **Step 2: Run it to see it fail**

Run: `tools/agentic/gate.sh narrow --lib investigator::error`
Expected: compile error, `no variant named ProviderHttp`.

- [ ] **Step 3: Add the variants** to `RunnerError`, before `Io`:

```rust
    /// The provider answered with a non-retryable HTTP failure, a redirect,
    /// or the connection or TLS handshake failed. One item fails.
    #[error("runner provider request failed")]
    ProviderHttp,
    /// The provider kept answering 429 or 5xx after the bounded retries.
    /// Affects every catalog: the loop backs off.
    #[error("runner provider is busy")]
    ProviderBusy,
    /// The provider stopped before finishing (`finish_reason` other than
    /// `stop`, usually `length`). One item fails.
    #[error("runner provider reply was truncated")]
    Truncated,
    /// The reply was over the size cap, not JSON, or had no message content.
    #[error("runner provider reply is invalid")]
    ProviderReply,
```

- [ ] **Step 4: Map them to fixed codes.** In `supervisor.rs`, add to the array in `failure_kind` (keep `Io` last):

```rust
        RunnerError::ProviderHttp,
        RunnerError::ProviderBusy,
        RunnerError::Truncated,
        RunnerError::ProviderReply,
```

and to `kind`:

```rust
        RunnerError::ProviderHttp => "provider_http",
        RunnerError::ProviderBusy => "provider_busy",
        RunnerError::Truncated => "truncated",
        RunnerError::ProviderReply => "provider_reply",
```

In `journal.rs` `valid_failure`, add `| "provider_http" | "provider_busy" | "truncated" | "provider_reply"` to the `matches!`.

- [ ] **Step 5: Run the test and the journal and supervisor suites**

Run: `tools/agentic/gate.sh narrow --lib investigator::`
Expected: PASS (the exhaustive `match` in `kind` now compiles).

- [ ] **Step 6: Commit**

```bash
git add src/investigator/error.rs src/investigator/journal.rs src/investigator/supervisor.rs
git commit -m "feat(maintenance): add provider failure codes"
```

---

### Task 2: Provider kinds in the runner config

**Files:**
- Modify: `src/investigator/config.rs` (whole file restructured)
- Modify: `src/investigator/claude.rs` (`ClaudeAdapter::new`, `resolve_binary`, `preflight_cli_with_cancel`)
- Modify: `src/investigator/client.rs:71-74` (unchanged call, compiles against new config)
- Modify: `src/investigator/supervisor.rs` (field reads, see Step 6)
- Modify: tests that read `config.claude_binary` (`src/investigator/supervisor_tests.rs:1134`, `:1951`, `src/bin/okf-maintenance/tests.rs`, `tests/investigator.rs`)
- Test: `tests/investigator.rs`

The old flat form must keep loading as `claude_cli`. The new form is:

```toml
endpoint = "https://catalog.example.com/mcp"
catalog = "example"
model = "provider-model-id"
state_dir = "/var/lib/okf-maintenance"
allow_model_upload = true

[provider]
kind = "openai_compatible_flatrate"
base_url = "https://gateway.example.com/v1"
```

- [ ] **Step 1: Write failing tests** in `tests/investigator.rs` (keep the existing tests; `BASE` stays the legacy flat form):

```rust
const FLATRATE: &str = r#"
endpoint = "https://example.com/mcp"
catalog = "pg"
model = "explicit-model"
state_dir = "/tmp/maintenance"
allow_model_upload = true

[provider]
kind = "openai_compatible_flatrate"
base_url = "https://gateway.example.com/v1"
"#;

const CLAUDE_TABLE: &str = r#"
endpoint = "https://example.com/mcp"
catalog = "pg"
model = "explicit-model"
state_dir = "/tmp/maintenance"

[provider]
kind = "claude_cli"
claude_binary = "/usr/bin/claude"
expected_claude_version = "2.0.0"
"#;

#[test]
fn investigator_config_legacy_flat_form_is_claude_cli() {
    let config = parse("");
    let claude = config.claude().expect("legacy form is claude_cli");
    assert_eq!(claude.claude_binary, std::path::PathBuf::from("/usr/bin/claude"));
    assert!(config.metered().is_some());
}

#[test]
fn investigator_config_claude_table_matches_legacy_form() {
    let table: RunnerConfig = toml::from_str(CLAUDE_TABLE).unwrap();
    table.validate().unwrap();
    assert_eq!(table.provider, parse("").provider);
}

#[test]
fn investigator_config_flatrate_loads_with_defaults() {
    let config: RunnerConfig = toml::from_str(FLATRATE).unwrap();
    config.validate().unwrap();
    config.validate_consent().unwrap();
    assert!(config.claude().is_none());
    assert!(config.metered().is_none());
    let ProviderConfig::OpenaiCompatibleFlatrate(settings) = &config.provider else {
        panic!("flat-rate kind expected");
    };
    assert_eq!(settings.max_output_tokens, 16_000);
    assert_eq!(settings.request_timeout_seconds, 300);
}

#[test]
fn investigator_config_refuses_bad_provider_forms() {
    for bad in [
        // Mixed forms: a flat Claude key beside a [provider] table.
        FLATRATE.replace("allow_model_upload = true", "claude_binary = \"/usr/bin/claude\""),
        // Unknown kind.
        FLATRATE.replace("openai_compatible_flatrate", "openai_compatible_metered"),
        // Unknown key inside the table.
        format!("{FLATRATE}temperature = 0\n"),
    ] {
        assert!(toml::from_str::<RunnerConfig>(&bad).is_err(), "{bad}");
    }
    for bad in [
        FLATRATE.replace("https://gateway", "http://gateway"),
        FLATRATE.replace("https://gateway.example.com/v1", "https://user:pw@gateway.example.com/v1"),
        format!("{FLATRATE}max_output_tokens = 0\n"),
        format!("{FLATRATE}request_timeout_seconds = 0\n"),
        format!("{FLATRATE}request_timeout_seconds = 1801\n"),
    ] {
        let config: RunnerConfig = toml::from_str(&bad).unwrap();
        assert_eq!(config.validate(), Err(RunnerError::Config), "{bad}");
    }
}

#[test]
fn investigator_config_flatrate_consent_needs_only_upload() {
    let config: RunnerConfig =
        toml::from_str(&FLATRATE.replace("allow_model_upload = true", "")).unwrap();
    assert_eq!(config.validate_consent(), Err(RunnerError::Config));
}

#[test]
fn investigator_config_run_once_refuses_loop_table() {
    assert!(toml::from_str::<RunnerConfig>(&format!("{FLATRATE}\n[loop]\nidle_min_seconds = 5\n")).is_err());
}
```

Add `use okf_mcp::investigator::config::ProviderConfig;` to the imports.

- [ ] **Step 2: Run them to see them fail**

Run: `tools/agentic/gate.sh narrow --test it investigator::investigator_config`
Expected: compile errors (`claude`, `metered`, `ProviderConfig`, `provider` do not exist).

- [ ] **Step 3: Restructure `config.rs`.** Replace `RunnerConfig`, `ConfigInput`, the `From` impl and `validate`/`validate_consent` with the following, keeping `load`, `binding`, `endpoint_url` and the default functions (add the three new defaults; keep the `cfg_attr` allow on each default fn).

```rust
/// Settings of the metered `claude_cli` provider (the Claude Code CLI).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClaudeCliConfig {
    pub claude_binary: PathBuf,
    pub expected_claude_version: String,
    #[serde(default)]
    pub acknowledge_inflight_budget_overshoot: bool,
    #[serde(default)]
    pub require_hard_billing_cap: bool,
    #[serde(default = "default_invocation_microusd")]
    pub invocation_microusd: u64,
    #[serde(default = "default_run_microusd")]
    pub run_microusd: u64,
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
}

/// The inference provider, chosen by `kind` in the `[provider]` table.
// `tag = "kind"` is serde's "internally tagged" form: the `kind` key picks
// the variant and the other keys fill it, like a discriminated union.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ProviderConfig {
    ClaudeCli(ClaudeCliConfig),
    OpenaiCompatibleFlatrate(FlatrateConfig),
}

impl ProviderConfig {
    /// The one environment variable holding this kind's provider key.
    #[cfg_attr(dylint_lib = "hyp_tracing", allow(uninstrumented_fn, reason = "trivial accessor or conversion: returns or maps a value, a span would record nothing new"))]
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
    pub invocation_microusd: u64,
    pub run_microusd: u64,
    pub observed_token_stop: u64,
}

/// `[loop]` settings of `run-loop`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LoopSettings {
    #[serde(default = "default_idle_min_seconds")]
    pub idle_min_seconds: u64,
    #[serde(default = "default_idle_max_seconds")]
    pub idle_max_seconds: u64,
}

impl Default for LoopSettings {
    #[cfg_attr(dylint_lib = "hyp_tracing", allow(uninstrumented_fn, reason = "trivial accessor or conversion: returns or maps a value, a span would record nothing new"))]
    fn default() -> Self {
        Self { idle_min_seconds: default_idle_min_seconds(), idle_max_seconds: default_idle_max_seconds() }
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

impl ConfigInput {
    // The parts shared by RunnerConfig and LoopConfig: the provider (legacy
    // or table) and the common keys, with `catalog` and `[loop]` returned
    // for the caller to accept or refuse.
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
                claude_binary: self.claude_binary.ok_or(ConfigShapeError("missing claude_binary"))?,
                expected_claude_version: self
                    .expected_claude_version
                    .ok_or(ConfigShapeError("missing expected_claude_version"))?,
                acknowledge_inflight_budget_overshoot: self.acknowledge_inflight_budget_overshoot.unwrap_or(false),
                require_hard_billing_cap: self.require_hard_billing_cap.unwrap_or(false),
                invocation_microusd: self.invocation_microusd.unwrap_or_else(default_invocation_microusd),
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
```

Defaults to add (each with the same `cfg_attr` allow as the existing ones): `default_max_output_tokens() -> u32 { 16_000 }`, `default_request_timeout_seconds() -> u64 { 300 }`, `default_idle_min_seconds() -> u64 { 60 }`, `default_idle_max_seconds() -> u64 { 3_600 }`.

Replace `validate`, `validate_consent` and add the accessors:

```rust
impl RunnerConfig {
    // load: unchanged.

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
                if flat.max_output_tokens == 0 || !(1..=1_800).contains(&flat.request_timeout_seconds) {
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
    #[cfg_attr(dylint_lib = "hyp_tracing", allow(uninstrumented_fn, reason = "trivial accessor or conversion: returns or maps a value, a span would record nothing new"))]
    pub fn claude(&self) -> Option<&ClaudeCliConfig> {
        match &self.provider {
            ProviderConfig::ClaudeCli(claude) => Some(claude),
            ProviderConfig::OpenaiCompatibleFlatrate(_) => None,
        }
    }

    /// Spending limits, or `None` for a flat-rate provider.
    #[cfg_attr(dylint_lib = "hyp_tracing", allow(uninstrumented_fn, reason = "trivial accessor or conversion: returns or maps a value, a span would record nothing new"))]
    pub fn metered(&self) -> Option<MeteredLimits> {
        self.claude().map(|claude| MeteredLimits {
            invocation_microusd: claude.invocation_microusd,
            run_microusd: claude.run_microusd,
            observed_token_stop: claude.observed_token_stop,
        })
    }
    // binding, endpoint_url: unchanged.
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
```

- [ ] **Step 4: Secrets by kind.** Replace `Secrets`:

```rust
pub struct Secrets {
    token: String,
    provider_key: String,
}

impl Secrets {
    /// Load the runner token and exactly the provider key `provider` names.
    /// Another kind's variable is never read.
    #[tracing::instrument(level = "debug", skip_all)]
    pub fn from_env(provider: &ProviderConfig) -> Result<Self, RunnerError> {
        // required(): unchanged inner fn.
        Ok(Self {
            token: required("OKF_MAINTENANCE_TOKEN")?,
            provider_key: required(provider.key_variable())?,
        })
    }
    // token(): unchanged.
    /// Explicit access for the provider request; never log this value.
    pub fn provider_key(&self) -> &str { &self.provider_key }
}
```

Keep the two `compile_fail` doc tests on `Secrets`.

- [ ] **Step 5: Update `claude.rs`.** In `ClaudeAdapter::new`, replace `secrets.anthropic_api_key()` with `secrets.provider_key()`, and read Claude settings through `config.claude().ok_or(RunnerError::Config)?` (fields `claude_binary`, `invocation_microusd`). In `resolve_binary`, use `config.claude().ok_or(RunnerError::Config)?.claude_binary`. In `preflight_cli_with_cancel`, right after the cancellation check, add:

```rust
    // Only the Claude CLI has an executable to inspect; other kinds have no
    // offline readiness beyond their validated configuration.
    let Some(claude) = config.claude() else {
        return Ok(());
    };
```

and compare the version with `claude.expected_claude_version`.

- [ ] **Step 6: Update the supervisor's field reads.** Every `self.config.invocation_microusd` / `run_microusd` / `observed_token_stop` read in `supervisor.rs` will now fail to compile. In this task only, keep behaviour identical by reading `self.config.metered().ok_or(RunnerError::Config)?.<field>` (Task 4 replaces these with the billing policy). Update the CLI call `Secrets::from_env()` in `src/bin/okf-maintenance.rs` to `Secrets::from_env(&config.provider)`.

> **Corrected (issue #1318, 2026-12-14).** Step 6 shipped as a private `Supervisor::limits(&self) -> Result<MeteredLimits, RunnerError>` helper (one `self.config.metered().ok_or(RunnerError::Config)` call site) rather than repeating the expression at each read. Task 4 replaces the helper with the billing policy; delete it there. Tests in the lib that vary one Claude setting (`f.config.observed_token_stop = ...`) use a `#[cfg(test)] RunnerConfig::claude_mut()` accessor in `config.rs`: write `f.config.claude_mut().observed_token_stop = ...`. `ClaudeCliConfig` and its fields carry doc comments, and `client_tests.rs` builds its `Secrets` from the parsed config's provider (`Secrets::from_env(&config.provider)`), so the config is parsed before the secrets.

- [ ] **Step 7: Update tests that use the old fields.** Replace `secrets.anthropic_api_key()` with `secrets.provider_key()` in `src/bin/okf-maintenance/tests.rs:84` and `tests/investigator.rs:210`. Replace `f.config.claude_binary` with `f.config.claude().unwrap().claude_binary` in `src/investigator/supervisor_tests.rs` and `src/bin/okf-maintenance/tests.rs`; tests that set `ANTHROPIC_API_KEY` keep working because the fixtures are `claude_cli`. In `tests/investigator.rs`, existing assertions on `defaults.acknowledge_inflight_budget_overshoot` etc. move to `defaults.claude().unwrap().<field>`. `tests/investigator_cli.rs:73` keeps loading the legacy example.

- [ ] **Step 8: Run the config tests and the whole investigator surface**

Run: `tools/agentic/gate.sh narrow --test it investigator::` then `tools/agentic/gate.sh narrow --lib investigator::` then `tools/agentic/gate.sh narrow --bin okf-maintenance`
Expected: PASS.

- [ ] **Step 9: fmt, lint, commit**

```bash
tools/agentic/gate.sh fmt && tools/agentic/gate.sh lint
git add -A src/investigator src/bin tests/investigator.rs
git commit -m "feat(maintenance): select the provider kind in a [provider] table"
```

---

### Task 3: Loop configuration

**Files:**
- Modify: `src/investigator/config.rs`
- Test: `tests/investigator.rs`

- [ ] **Step 1: Write failing tests**

```rust
const LOOP: &str = r#"
endpoint = "https://example.com/mcp"
model = "explicit-model"
state_dir = "/tmp/maintenance"
allow_model_upload = true

[provider]
kind = "openai_compatible_flatrate"
base_url = "https://gateway.example.com/v1"
"#;

#[test]
fn investigator_loop_config_loads_and_makes_turn_configs() {
    let file = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(file.path(), format!("{LOOP}\n[loop]\nidle_min_seconds = 5\n")).unwrap();
    let config = LoopConfig::load(file.path()).unwrap();
    assert_eq!(config.settings().idle_min_seconds, 5);
    assert_eq!(config.settings().idle_max_seconds, 3_600);
    let turn = config.for_catalog("alpha", std::path::Path::new("/tmp/maintenance/catalogs/x")).unwrap();
    assert_eq!(turn.catalog, "alpha");
    assert_eq!(turn.state_dir, std::path::PathBuf::from("/tmp/maintenance/catalogs/x"));
    turn.validate_consent().unwrap();
}

#[test]
fn investigator_loop_config_refusals() {
    for bad in [
        // run-loop discovers catalogs.
        format!("catalog = \"pg\"\n{LOOP}"),
        // Metered kinds cannot run the loop.
        CLAUDE_TABLE.replace("catalog = \"pg\"\n", "allow_model_upload = true\n"),
        format!("{LOOP}\n[loop]\nidle_min_seconds = 0\n"),
        format!("{LOOP}\n[loop]\nidle_min_seconds = 100\nidle_max_seconds = 99\n"),
    ] {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), &bad).unwrap();
        assert_eq!(LoopConfig::load(file.path()).err(), Some(RunnerError::Config), "{bad}");
    }
}
```

Import `LoopConfig` from `okf_mcp::investigator::config`.

- [ ] **Step 2: Run to see it fail**

Run: `tools/agentic/gate.sh narrow --test it investigator::investigator_loop_config`
Expected: compile error, `LoopConfig` not found.

- [ ] **Step 3: Implement `LoopConfig`** in `config.rs`:

```rust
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
        if input.catalog.is_some() {
            return Err(RunnerError::Config);
        }
        let (template, settings) = input.resolve().map_err(|_| RunnerError::Config)?;
        let config = Self { template, settings: settings.unwrap_or_default() };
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
    #[cfg_attr(dylint_lib = "hyp_tracing", allow(uninstrumented_fn, reason = "trivial accessor or conversion: returns or maps a value, a span would record nothing new"))]
    pub fn settings(&self) -> LoopSettings { self.settings }

    /// The loop's state root (the configured `state_dir`).
    #[cfg_attr(dylint_lib = "hyp_tracing", allow(uninstrumented_fn, reason = "trivial accessor or conversion: returns or maps a value, a span would record nothing new"))]
    pub fn state_dir(&self) -> &Path { &self.template.state_dir }

    /// The provider, for `Secrets::from_env`.
    #[cfg_attr(dylint_lib = "hyp_tracing", allow(uninstrumented_fn, reason = "trivial accessor or conversion: returns or maps a value, a span would record nothing new"))]
    pub fn provider(&self) -> &ProviderConfig { &self.template.provider }

    /// The MCP endpoint, for the directory connection.
    #[cfg_attr(dylint_lib = "hyp_tracing", allow(uninstrumented_fn, reason = "trivial accessor or conversion: returns or maps a value, a span would record nothing new"))]
    pub fn endpoint(&self) -> &str { &self.template.endpoint }

    /// One turn's validated config: this catalog, journaled in `journal_dir`.
    #[tracing::instrument(level = "debug", skip_all)]
    pub fn for_catalog(&self, catalog: &str, journal_dir: &Path) -> Result<RunnerConfig, RunnerError> {
        let mut config = self.template.clone();
        config.catalog = catalog.to_owned();
        config.state_dir = journal_dir.to_owned();
        config.validate()?;
        Ok(config)
    }
}
```

- [ ] **Step 4: Run tests**

Run: `tools/agentic/gate.sh narrow --test it investigator::`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add src/investigator/config.rs tests/investigator.rs
git commit -m "feat(maintenance): add run-loop configuration"
```

---

### Task 4: Billing policy and the adapter's deadline in the supervisor

**Files:**
- Modify: `src/investigator/types.rs` (`ModelRequest`, `ModelUsage`)
- Modify: `src/investigator/claude.rs` (`Inference` trait, `ClaudeAdapter::infer`)
- Modify: `src/investigator/journal.rs` (`follows`, ~line 512)
- Modify: `src/investigator/supervisor.rs` (`budget`, `observed_budget`, invocation start ~line 785-823)
- Test: `src/investigator/supervisor_tests.rs`, journal tests in `src/investigator/journal.rs`

- [ ] **Step 1: Write failing tests.** In `supervisor_tests.rs`, add a flat-rate fixture variant and two tests. Add next to `Fixture::new`:

```rust
    fn flatrate() -> Self {
        let mut fixture = Self::new();
        fixture.config.provider = ProviderConfig::OpenaiCompatibleFlatrate(FlatrateConfig {
            base_url: "https://gateway.example.com/v1".into(),
            max_output_tokens: 16_000,
            request_timeout_seconds: 300,
        });
        fixture
    }
```

Then, using the file's existing helpers for a scripted catalog client and a successful `FakeInference` (follow the shape of the existing "completes a batch" test in this file; reuse its server script), write:

```rust
#[tokio::test]
async fn flatrate_ignores_usd_and_token_totals() {
    // Arrange: a two-item batch whose fake usage is far above every metered limit.
    let f = Fixture::flatrate();
    let inference = FakeInference::with_usage(ModelUsage {
        input: 10_000_000, output: 10_000_000, cache_creation: 0, cache_read: 0,
        cost_microusd: 50_000_000,
    });
    // Act
    let summary = run_two_item_batch(&f, inference).await;
    // Assert: both items reported, no budget stop.
    assert_eq!(summary.reason, "completed");
    assert_eq!(summary.reported, 2);
}

#[tokio::test]
async fn flatrate_requests_carry_no_budget() {
    let f = Fixture::flatrate();
    let inference = FakeInference::default_ok();
    run_two_item_batch(&f, inference.clone()).await;
    assert!(inference.requests().iter().all(|r| r.budget_usd.is_none()));
}
```

If `FakeInference` has no `with_usage` / `requests` / `default_ok` helpers, add them in the test file: `with_usage` stores the usage it returns, `requests` returns the `ModelRequest`s it saw (keep them in a `std::sync::Mutex<Vec<ModelRequest>>`). `run_two_item_batch` is a local helper wrapping the existing two-lease script and `run_once`. The existing `FakeInference::infer` asserts `j.reserved_microusd >= 100_000`; make that assertion apply only when `f.config.metered().is_some()` (store a `metered: bool` in the fake).

In `journal.rs` tests, add a test that a flat-rate start (invocations +1, `reserved_microusd` unchanged, accounting unknown) passes `follows`, by copying the existing test that checks a metered start and leaving `reserved_microusd` unchanged.

> **Corrected (issue #1321, 2026-12-14).** Task 5 shipped with these differences from Step 1. No `run_two_item_batch`, `FakeInference::scripted`, `ok_result`, `with_renewal_due` or `crash_at_first_submit` exist; the tests use the file's `run` helper and `f.client(2)`. `FakeInference` gained an `error_first: Option<RunnerError>` field (fails only call 0; the existing `error` fails every call), set through the test helper `failing_first(error, delay)`, and the file gained a `submissions(&client)` helper. The renewal test uses a 70 s call, as `investigator_supervisor_renews_queued_work` does. The crash test seeds a journal in the saved failed state (`ProposalReady`, zero usage, no proposal, `failure: truncated`) with `Fixture::seed` and runs once; it does not crash a fake server. The journal test builds on `started_state()` with `reserved_microusd = 0`. Step 3 differs in `submit`: the condition is `ProposalReady && proposal.is_some() && failure != invalid_proposal`, not `failure.is_none()`. Otherwise it is as written; `failed_call` lives in `journal.rs` as `pub(super)` and `generic` takes `(rejection, failure)`. The test fake's `min_reserved` assertion is set to 0 for flat-rate tests (`failing_first(error, delay, min_reserved)`).

- [ ] **Step 2: Run to see them fail**

Run: `tools/agentic/gate.sh narrow --lib investigator::supervisor::tests::flatrate` then `tools/agentic/gate.sh narrow --lib investigator::journal` (`cargo test` takes one filter)
Expected: FAIL: the flat-rate run stops with `budget` (Task 2's shim reads metered limits) and the journal refuses an unchanged reservation.

- [ ] **Step 3: Types.** In `types.rs`:

```rust
pub struct ModelRequest {
    pub prompt: String,
    pub model: String,
    /// Spending cap for this call; `Some` only for metered providers.
    pub budget_usd: Option<String>,
}
```

and add `Default` to `ModelUsage`'s derive list.

- [ ] **Step 4: The `Inference` trait** in `claude.rs` gets a deadline with a default, so existing fakes compile unchanged:

```rust
pub trait Inference: Send + Sync {
    fn infer(
        &self,
        request: ModelRequest,
        cancel: CancellationToken,
    ) -> impl std::future::Future<Output = Result<ModelResult, RunnerError>> + Send;

    /// Longest time one `infer` call may take, retries included. The
    /// supervisor treats a call still running past it as a child failure.
    #[cfg_attr(dylint_lib = "hyp_tracing", allow(uninstrumented_fn, reason = "trivial accessor or conversion: returns or maps a value, a span would record nothing new"))]
    fn deadline(&self) -> std::time::Duration {
        CHILD_TIMEOUT
    }
}
```

In `ClaudeAdapter::infer`, take the budget with `let budget_usd = request.budget_usd.as_deref().ok_or(RunnerError::Config)?;` and pass `budget_usd` to `decimal_microusd`.

- [ ] **Step 5: Journal.** In `follows` (the `if started > 0 && (...)` block), delete the clause `|| self.reserved_microusd <= previous.reserved_microusd`. The non-decrease check earlier in `follows` (`self.reserved_microusd < previous.reserved_microusd`) still holds. Update the doc comment on `save`: "reserves a new invocation (+1 count, a reservation that never decreases, accounting unknown)". Delete or invert any existing journal test that expects an unchanged reservation to be refused.

- [ ] **Step 6: Supervisor billing.** Replace `observed_budget` and `budget`:

```rust
    // Metered providers stop on observed tokens and cost. Flat-rate
    // providers record usage but never stop on it.
    #[tracing::instrument(level = "trace", skip_all)]
    fn observed_budget(&self) -> Result<(), RunnerError> {
        let Some(limits) = self.config.metered() else {
            return Ok(());
        };
        if tokens(&self.journal.usage).is_none_or(|n| n >= limits.observed_token_stop)
            || self.journal.usage.cost_microusd > limits.run_microusd
            || self.journal.work.iter().any(|w| {
                w.usage.as_ref().is_some_and(|u| u.cost_microusd > limits.invocation_microusd)
            })
        {
            return Err(RunnerError::Budget);
        }
        Ok(())
    }
    #[tracing::instrument(level = "trace", skip_all)]
    fn budget(&self) -> Result<(), RunnerError> {
        self.check(false)?;
        if self.journal.invocations >= self.config.max_invocations {
            return Err(RunnerError::Budget);
        }
        let Some(limits) = self.config.metered() else {
            return Ok(());
        };
        if !self.journal.accounting_known {
            return Err(RunnerError::UnknownAccounting);
        }
        self.observed_budget()?;
        if self
            .journal
            .reserved_microusd
            .max(self.journal.usage.cost_microusd)
            .checked_add(limits.invocation_microusd)
            .is_none_or(|n| n > limits.run_microusd)
        {
            return Err(RunnerError::Budget);
        }
        Ok(())
    }
```

At the invocation start, replace the reservation and the request:

```rust
                let reservation = self.config.metered().map_or(0, |m| m.invocation_microusd);
                self.journal.reserved_microusd = self
                    .journal
                    .reserved_microusd
                    .checked_add(reservation)
                    .ok_or(RunnerError::Budget)?;
                self.journal.accounting_known = false;
                self.save()?;
                let request = ModelRequest {
                    prompt,
                    model: self.config.model.clone(),
                    budget_usd: self.config.metered().map(|m| {
                        format!("{}.{:06}", m.invocation_microusd / 1_000_000, m.invocation_microusd % 1_000_000)
                    }),
                };
```

and the child deadline: `until: Instant::now() + inference.deadline(),`. Delete the now-unused `const CHILD`. Remove Task 2's `metered().ok_or(...)` shims.

- [ ] **Step 7: Run**

Run: `tools/agentic/gate.sh narrow --lib investigator::`
Expected: PASS, including every existing metered supervisor test unchanged.

> **Corrected (issue #1320, 2026-12-14).** Task 4 shipped with these differences from the steps above. Step 1: no `with_usage` / `default_ok` / `run_two_item_batch` helpers; `FakeInference` gained `min_reserved`, `deadline` and `requests` fields and the tests use the file's existing `run` helper (`lavish_flatrate_inference()` sets the huge usage). There is also a metered test that the request carries `"0.100000"` and a test that the supervisor honours `Inference::deadline()`. The journal test is `investigator_journal_flatrate_start_keeps_reservation`; the existing `..._forward_start_and_no_model_failure` test now saves the metered start with invocations and reservation together (the unchanged-reservation refusal is gone). Step 4: the trait default is `fn deadline(&self) -> Duration` (`Duration` is already imported in `claude.rs`). Step 6: `Supervisor::limits()` is deleted and `budget()` keeps the `max_invocations` check for both kinds before the metered-only checks (the `UnknownAccounting` check still applies to both). `ModelUsage` gained `Default` as planned. `config.metered()` returns `Option<MeteredLimits>` (`Copy`), so call sites use it by value. Later tasks (5, 6, 10, 11) use only `budget_usd: None`, `deadline()` and the unchanged-reservation rule, all as shipped; no edits needed there.

- [ ] **Step 8: Commit**

```bash
tools/agentic/gate.sh fmt && tools/agentic/gate.sh lint
git add src/investigator
git commit -m "feat(maintenance): apply a billing policy per provider kind"
```

---

### Task 5: Per-item provider failures under flat rate

**Files:**
- Modify: `src/investigator/supervisor.rs` (`record_model` ~line 885, the recovery filter ~line 745, `submit` ~line 941, `generic` ~line 1069, the cleanup `matches!` ~line 222)
- Modify: `src/investigator/journal.rs` (`validate`'s `ProposalReady` arm ~line 355)
- Test: `src/investigator/supervisor_tests.rs`

Under flat rate, a failed call for one item (`ProviderHttp`, `Truncated`, `ProviderReply`, `InvalidProposal`) fails that item and the run continues; `ProviderBusy` stops the run cleanly. Metered behaviour is unchanged (any failure is `unknown_accounting`).

> **Corrected (issue #1657, 2026-12-14).** The design says a flat-rate run does not require `accounting_known`, and the sentence above is extended to match. Under flat rate a call whose task failed without a result, or which ran past its own `Inference::deadline()`, is now also a per-item failure with the fixed code `child` (zero usage, the item reported failed with "Model call failed: child"), and the run continues within `max_invocations` and the run deadline. For the overdue case the supervisor cancels that one call, waits for it and records the failure; `check` and the heartbeat raise `child` as a run stop only for metered runs. `child` joins `item_failure` in `supervisor.rs` and `failed_call` in `journal.rs`. Also per-item under flat rate: a crash-interrupted invocation found on recovery (`InvocationStarted`); `run_once` turns it into a `ProposalReady` item with zero usage and failure `child`, sets `accounting_known`, never repeats the call for that item, and the run continues (a repeated flat-rate call is free, but it is not resumed). Still run-ending under flat rate: a call that returns `cancelled` (process cancellation, the run-loop contract: the run stops after the in-flight call, `unknown_accounting`) and `provider_busy`. Metered behaviour is unchanged, including recovery of an interrupted invocation (`unknown_accounting`): every unknown outcome ends the run with `unknown_accounting`. Token usage is still recorded when known. Later tasks are unaffected: `runloop.rs` already maps any other reason to a failed catalog, and a flat-rate `child` no longer reaches it as a run reason.

- [ ] **Step 1: Write failing tests**

```rust
#[tokio::test]
async fn flatrate_item_failure_reports_that_item_and_continues() {
    for error in [RunnerError::ProviderHttp, RunnerError::Truncated, RunnerError::ProviderReply, RunnerError::InvalidProposal] {
        // Arrange: first call fails with `error`, second succeeds.
        let f = Fixture::flatrate();
        let inference = FakeInference::scripted(vec![Err(error), Ok(ok_result())]);
        // Act
        let summary = run_two_item_batch(&f, inference).await;
        // Assert
        assert_eq!(summary.reason, "completed", "{error:?}");
        assert_eq!(summary.failed, 1);
        assert_eq!(summary.reported, 1);
        assert!(summary.accounting_known);
    }
}

#[tokio::test]
async fn flatrate_busy_provider_stops_the_run_cleanly() {
    let f = Fixture::flatrate();
    let inference = FakeInference::scripted(vec![Err(RunnerError::ProviderBusy)]);
    let summary = run_two_item_batch(&f, inference).await;
    assert_eq!(summary.reason, "provider_busy");
    // The run is closed: no journal left unresolved.
    let journal = f.store.load().unwrap().unwrap();
    assert!(journal.terminal);
}

#[tokio::test]
async fn metered_item_failure_is_still_unknown_accounting() {
    let f = Fixture::new();
    let inference = FakeInference::scripted(vec![Err(RunnerError::Truncated)]);
    let summary = run_two_item_batch(&f, inference).await;
    assert_eq!(summary.reason, "unknown_accounting");
}

#[tokio::test]
async fn flatrate_cancelled_call_keeps_the_unknown_accounting_stop() {
    // A call interrupted by cancellation has an unknown fate even at a flat
    // rate: it is not a settled failure, so today's path applies and the
    // journal save succeeds.
    let f = Fixture::flatrate();
    let inference = FakeInference::scripted(vec![Err(RunnerError::Cancelled)]);
    let summary = run_two_item_batch(&f, inference).await;
    assert_eq!(summary.reason, "unknown_accounting");
}

#[tokio::test]
async fn flatrate_item_failure_survives_a_renewal_before_its_submission() {
    // Arrange: leases close enough to expiry that `submit`'s first heartbeat
    // renews and saves the journal before the failed item's Submit is
    // prepared (set the lease expiry the way
    // `investigator_supervisor_renews_queued_work` does).
    let f = Fixture::flatrate().with_renewal_due();
    let inference = FakeInference::scripted(vec![Err(RunnerError::Truncated), Ok(ok_result())]);
    // Act
    let summary = run_two_item_batch(&f, inference).await;
    // Assert: the intervening save succeeded and the run went on.
    assert_eq!(summary.reason, "completed");
    assert_eq!((summary.failed, summary.reported), (1, 1));
}

#[tokio::test]
async fn flatrate_item_failure_recovers_after_a_crash_before_submission() {
    // Arrange: the call fails, the journal is saved, and the process dies
    // before `submit` (the fake server drops the connection at the first
    // `maintenance_submit`, the way the crash-recovery tests do).
    let f = Fixture::flatrate().crash_at_first_submit();
    let inference = FakeInference::scripted(vec![Err(RunnerError::Truncated)]);
    let _ = run_two_item_batch(&f, inference).await;
    // Act: the next turn recovers the journal.
    let summary = run_two_item_batch(&f, FakeInference::scripted(vec![Ok(ok_result())])).await;
    // Assert: a settled flat-rate failure is not unknown accounting; the
    // failed item is reported failed and no call is repeated for it.
    assert_ne!(summary.reason, "unknown_accounting");
    assert!(summary.accounting_known);
}
```

In `journal.rs`'s tests, add:

```rust
#[test]
fn a_failed_flatrate_call_saves_as_proposal_ready_without_a_proposal() {
    // Arrange: a flat-rate invocation started (reuse `started_state()` with
    // `reserved_microusd` unchanged, as Task 4's flat-rate start test does).
    let dir = tempfile::Builder::new().tempdir_in("/var/tmp").unwrap();
    let store = JournalStore::open(dir.path(), &binding()).unwrap();
    let (state, _) = flatrate_started_state();
    store.save(&state).unwrap();
    // Act: the call failed.
    let mut failed = state.clone();
    failed.work[0].phase = Phase::ProposalReady;
    failed.work[0].usage = Some(ModelUsage::default());
    failed.work[0].failure = Some("truncated".into());
    failed.accounting_known = true;
    // Assert: valid and a permitted successor, and stays valid on abandonment.
    store.save(&failed).unwrap();
    // A proposal-less ProposalReady is still refused for any other failure.
    let mut other = failed.clone();
    other.work[0].failure = Some("permission".into());
    assert_eq!(store.save(&other), Err(RunnerError::Journal));
    let mut abandoned = failed;
    abandoned.leases.clear();
    abandoned.mark_terminal().unwrap();
    store.save(&abandoned).unwrap();
    assert_eq!(abandoned.work[0].failure.as_deref(), Some("truncated"));
}
```

(`flatrate_started_state` is `started_state` with the flat-rate start from Task 4; add it beside that test.)

`with_renewal_due` and `crash_at_first_submit` are small `Fixture` builders over knobs the fake server already has (lease expiry, dropping a response); add them if they do not exist yet.

`FakeInference::scripted` pops one result per call; `ok_result()` builds a `ModelResult` with a valid proposal for the fixture's packet (reuse what the existing happy-path test returns). Find how the existing test checks the submissions the fake server received and also assert that the failed item's `maintenance_submit` had `outcome: "failed"` and a summary containing the code (e.g. `"truncated"`).

- [ ] **Step 2: Run to see them fail**

Run: `tools/agentic/gate.sh narrow --lib investigator::supervisor::tests::flatrate`
Expected: FAIL with reason `unknown_accounting`.

- [ ] **Step 3: Implement.** Add helpers near `generic`:

```rust
// Failures of one item's model call that leave the run able to continue.
#[cfg_attr(dylint_lib = "hyp_tracing", allow(uninstrumented_fn, reason = "per-element predicate: a pure check called per item"))]
fn item_failure(code: &str) -> bool {
    matches!(code, "invalid_proposal" | "provider_http" | "truncated" | "provider_reply")
}
```

Change `generic` to take the failure code too:

```rust
fn generic(rejection: Option<&str>, failure: Option<&str>) -> Submission {
    let summary = match (rejection, failure) {
        (Some(reason), _) => format!("Proposal rejected: {reason}"),
        (None, Some(code)) if item_failure(code) => format!("Model call failed: {code}"),
        _ => "Investigation stopped without a usable assessment".into(),
    };
    Submission {
        outcome: WorkOutcome::Failed,
        assessment: Assessment::NotAssessed,
        summary,
        evidence: vec![],
        findings: vec![],
        reported_tokens: None,
    }
}
```

and call it in `submit` as `generic(work.rejection.as_deref(), work.failure.as_deref())`.

In `record_model`, before the existing `else` branch (the unknown-accounting one), handle flat-rate errors. Restructure the function head:

```rust
    fn record_model(&mut self, index: usize, result: Result<ModelResult, RunnerError>) -> Result<(), RunnerError> {
        // Only a call that came back with a provider or decode failure is a
        // settled flat-rate failure. Anything else (`Cancelled`, `Child`, a
        // deadline) keeps today's conservative path below: the call's fate is
        // unknown, so it is `unknown_accounting` and never repeated.
        if self.config.metered().is_none() {
            if let Err(error) = &result {
                if failed_call(kind(*error)) {
                    return self.record_flatrate_failure(index, *error);
                }
            }
        }
        // ... existing body unchanged ...
    }

    // Flat rate: a failed call costs nothing, so its usage is recorded as
    // zero and accounting becomes known (`follows` allows unknown -> known
    // only when usage is recorded and nothing is unresolved). The item moves
    // to `ProposalReady` with no proposal and its failure code
    // (InvocationStarted -> ProposalReady is a permitted step), a state that
    // `validate` accepts with the change below. It must NOT move to
    // `SubmissionPending` here: `validate` allows that phase only together
    // with the matching pending Submit, and `stop` (busy provider) or a
    // renewal in `submit`'s heartbeat saves before that Submit exists.
    // `submit` makes that step atomically, as for any other item.
    #[tracing::instrument(level = "trace", skip_all)]
    fn record_flatrate_failure(&mut self, index: usize, error: RunnerError) -> Result<(), RunnerError> {
        let work = &mut self.journal.work[index];
        work.phase = Phase::ProposalReady;
        work.usage = Some(ModelUsage::default());
        work.failure = Some(kind(error).into());
        self.journal.accounting_known = true;
        self.save()?;
        if item_failure(kind(error)) {
            Ok(())
        } else {
            Err(error)
        }
    }
```

In `journal.rs`, let `ProposalReady` hold no proposal only when its failure is a failed call (a proposal that is present stays valid with any failure, as a metered rejected proposal does today) (import it in `supervisor.rs` as `super::journal::failed_call`):

```rust
// Codes of a flat-rate model call that came back with an error: recorded as
// `ProposalReady` with zero usage and no proposal. `invalid_proposal` is here
// because the adapter's `decode_proposal` returns it with no proposal to
// keep; a proposal rejected later by `to_submission` keeps its proposal (and
// its `rejection`), as today. Make it `pub(super)` so `supervisor.rs` uses
// the same list when routing errors.
#[cfg_attr(dylint_lib = "hyp_tracing", allow(uninstrumented_fn, reason = "per-element predicate: a pure check called per item"))]
pub(super) fn failed_call(code: &str) -> bool {
    matches!(code, "provider_http" | "provider_busy" | "truncated" | "provider_reply" | "invalid_proposal")
}
```

and change the `ProposalReady` arm of `validate` to:

```rust
                Phase::ProposalReady
                    if work.packet.is_none()
                        || work.usage.is_none()
                        || work.proposal.is_none() && !work.failure.as_deref().is_some_and(failed_call) =>
                {
                    return Err(bad)
                }
```

In `submit` (~line 941), build findings only from a proposal with no failure: add `&& work.proposal.is_some()` to the condition (keep the `invalid_proposal` check: a reconciled `unknown_accounting` proposal still reports as findings, so `failure.is_none()` is wrong). A `ProposalReady` item can also carry `unknown_accounting` (a reconciled proposal), so the condition is not `failure.is_none()`; a failed call has no proposal and goes to `generic(...)`, which receives the failure code only when there is no proposal (a recovered rejected proposal keeps the generic summary). `mark_terminal` and the recovery gate need no change: the item is neither `InvocationStarted` nor `unknown_accounting`.

Check that `submit` builds `generic(...)` for this item (its failure is set) and does not overwrite `failure` (it only fills one in when none is set and the phase is not `ProposalReady`). In `execute`'s recovery filter, replace `.filter(|failure| *failure != kind(RunnerError::InvalidProposal))` with `.filter(|failure| !item_failure(failure))`. Add `| RunnerError::ProviderBusy` to the cleanup `matches!` list in `run_once_with_deadline`, so a busy provider closes the run.

- [ ] **Step 4: Run**

Run: `tools/agentic/gate.sh narrow --lib investigator::`
Expected: PASS.

- [ ] **Step 5: Full gate and commit**

```bash
tools/agentic/gate.sh fmt && tools/agentic/gate.sh lint && tools/agentic/gate.sh test
git add src/investigator
git commit -m "feat(maintenance): fail one item, not the run, on a flat-rate call failure"
```

---

### Task 6: The OpenAI-compatible adapter

**Files:**
- Create: `src/investigator/openai.rs`
- Modify: `src/investigator/claude.rs` (make the lock shared: `pub(crate) static INFERENCE_LOCK`, rename uses of `PROCESS_LOCK`)
- Modify: `src/investigator/mod.rs` (`pub mod openai;`)
- Test: `src/investigator/openai_tests.rs` (new, `#[path]` module)

- [ ] **Step 1: Write the failing tests** in `src/investigator/openai_tests.rs`. They run an axum server on `127.0.0.1:0` that records each request and replies from a script:

```rust
use std::sync::{Arc, Mutex};

use axum::{extract::State, http::{HeaderMap, StatusCode}, response::IntoResponse, routing::post, Json, Router};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use super::*;
use crate::investigator::{error::RunnerError, proposal::proposal_schema, types::ModelRequest};

#[derive(Clone, Default)]
struct Script {
    replies: Arc<Mutex<Vec<(StatusCode, Vec<(&'static str, String)>, String)>>>,
    seen: Arc<Mutex<Vec<(HeaderMap, Value)>>>,
}

async fn handle(State(s): State<Script>, headers: HeaderMap, Json(body): Json<Value>) -> impl IntoResponse {
    s.seen.lock().unwrap().push((headers, body));
    let (status, extra, text) = s.replies.lock().unwrap().remove(0);
    let mut response = (status, text).into_response();
    for (name, value) in extra {
        response.headers_mut().insert(name, value.parse().unwrap());
    }
    response
}

async fn serve(replies: Vec<(StatusCode, Vec<(&'static str, String)>, String)>) -> (String, Script) {
    let script = Script { replies: Arc::new(Mutex::new(replies)), ..Script::default() };
    let app = Router::new().route("/v1/chat/completions", post(handle)).with_state(script.clone());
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
    }).to_string()
}

const PROPOSAL: &str = r#"{"summary":"nothing found","findings":[]}"#;

fn adapter(base: &str) -> OpenAiCompatibleAdapter {
    OpenAiCompatibleAdapter::loopback(base, "test-model", 1_000, 5, "test-only-key")
}

fn request() -> ModelRequest {
    ModelRequest { prompt: "packet".into(), model: "test-model".into(), budget_usd: None }
}

#[tokio::test]
async fn sends_a_strict_schema_request_and_maps_usage() {
    let (base, script) = serve(vec![(StatusCode::OK, vec![], completion("stop", PROPOSAL))]).await;
    let result = adapter(&base).infer(request(), CancellationToken::new()).await.unwrap();
    assert_eq!(result.proposal.summary, "nothing found");
    assert_eq!((result.usage.input, result.usage.output), (81, 270));
    assert_eq!((result.usage.cache_read, result.usage.cache_creation), (5, 7));
    assert_eq!(result.usage.cost_microusd, 0);
    let seen = script.seen.lock().unwrap();
    let (headers, body) = &seen[0];
    assert_eq!(headers["authorization"], "Bearer test-only-key");
    assert_eq!(body["model"], "test-model");
    assert_eq!(body["max_tokens"], 1_000);
    assert_eq!(body["messages"], json!([{"role": "user", "content": "packet"}]));
    assert_eq!(body["response_format"]["type"], "json_schema");
    assert_eq!(body["response_format"]["json_schema"]["strict"], true);
    assert_eq!(body["response_format"]["json_schema"]["schema"], proposal_schema());
}

#[tokio::test]
async fn maps_failures_to_fixed_codes() {
    let too_big = "x".repeat(BODY_CAP + 1);
    for (reply, expected) in [
        ((StatusCode::OK, vec![], completion("length", "")), RunnerError::Truncated),
        ((StatusCode::OK, vec![], "not json".to_string()), RunnerError::ProviderReply),
        ((StatusCode::OK, vec![], json!({"choices": []}).to_string()), RunnerError::ProviderReply),
        ((StatusCode::OK, vec![], too_big), RunnerError::ProviderReply),
        ((StatusCode::OK, vec![], completion("stop", "{\"summary\":1}")), RunnerError::InvalidProposal),
        ((StatusCode::BAD_REQUEST, vec![], "secret detail".to_string()), RunnerError::ProviderHttp),
        ((StatusCode::FOUND, vec![("location", "http://example.com/".into())], String::new()), RunnerError::ProviderHttp),
    ] {
        let (base, _) = serve(vec![reply]).await;
        let error = adapter(&base).infer(request(), CancellationToken::new()).await.err();
        assert_eq!(error, Some(expected));
    }
}

#[tokio::test(start_paused = true)]
async fn retries_busy_replies_then_succeeds_or_gives_up() {
    let busy = |after: Option<&str>| (
        StatusCode::TOO_MANY_REQUESTS,
        after.map(|a| vec![("retry-after", a.to_string())]).unwrap_or_default(),
        String::new(),
    );
    let (base, script) = serve(vec![busy(Some("1")), (StatusCode::OK, vec![], completion("stop", PROPOSAL))]).await;
    assert!(adapter(&base).infer(request(), CancellationToken::new()).await.is_ok());
    assert_eq!(script.seen.lock().unwrap().len(), 2);

    let (base, script) = serve(vec![busy(None), (StatusCode::BAD_GATEWAY, vec![], String::new()), busy(Some("999"))]).await;
    assert_eq!(adapter(&base).infer(request(), CancellationToken::new()).await.err(), Some(RunnerError::ProviderBusy));
    assert_eq!(script.seen.lock().unwrap().len(), 3);
}

#[tokio::test]
async fn cancellation_wins_during_a_request() {
    // A server that never answers.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    tokio::spawn(async move { let _keep = listener.accept().await; std::future::pending::<()>().await });
    let cancel = CancellationToken::new();
    let call = tokio::spawn({ let cancel = cancel.clone(); async move { adapter(&base).infer(request(), cancel).await } });
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    cancel.cancel();
    let result = crate::test_net::bounded("the cancelled provider call", call).await;
    assert_eq!(result.unwrap().err(), Some(RunnerError::Cancelled));
}

#[test]
fn deadline_covers_every_attempt_and_wait() {
    let adapter = OpenAiCompatibleAdapter::loopback("http://127.0.0.1:1/v1", "m", 1, 5, "k");
    assert_eq!(adapter.deadline(), std::time::Duration::from_secs(3 * 5 + 2 * 60 + 10));
}
```

Note on paused time: with `start_paused = true`, tokio's clock auto-advances through the retry sleeps, but the real socket I/O still completes normally.

- [ ] **Step 2: Run to see them fail**

> **Corrected (issue #1322, 2026-12-14).** Task 6 shipped with these differences from the steps above. Usage: OpenAI's `prompt_tokens` already includes the cached subsets, and the supervisor totals `input + output + cache_creation + cache_read`, so `input` is `prompt_tokens` minus `created_cache_tokens` and `cached_tokens` (saturating); the Step 1 usage test expects input 69 and a total of 81 + 270. Tests: the file has 14 tests, not 5. It adds a cached-above-prompt case, a reply without `usage` (absent, null, `{}`, null details) that records zeros, paused-time cases for an oversized `Retry-After` on the first reply (60 s cap), the 2 s and 4 s backoff and cancellation during a retry wait (one POST only, bounded readiness wait), a captured-tracing test with sentinel key, prompt and body strings on success and failure paths, and three `new` tests (valid https, plain http, URL credentials, empty or malformed keys) built on a `Secrets::for_test(token).with_provider_key(key)` (`with_provider_key` is a `#[cfg(test)]` helper added to `config.rs` next to Task 8's `for_test`). Stub replies use a `Reply` type alias (clippy `type_complexity`). Run the narrowed gate as `tools/agentic/gate.sh narrow --lib -- investigator::openai` (the filter goes after `--`). `PROCESS_LOCK` is now `INFERENCE_LOCK` everywhere. Later tasks (7, 11) use only `OpenAiCompatibleAdapter::new(&config, &secrets)`, as planned; a later task that needs a `Secrets` in tests can use `Secrets::for_test(token).with_provider_key(key)`.

Run: `tools/agentic/gate.sh narrow --lib -- investigator::openai`
Expected: compile error, module not found.

- [ ] **Step 3: Implement `src/investigator/openai.rs`:**

```rust
//! OpenAI-compatible `chat/completions` inference for flat-rate providers.
//!
//! One HTTPS request per item, strict `json_schema` output, a capped reply,
//! no redirects and a bounded retry on 429 and 5xx. Reply bodies, prompts and
//! the key never reach an error or a log line.

use std::time::Duration;

use reqwest::{header::RETRY_AFTER, StatusCode, Url};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use super::{
    claude::{Inference, INFERENCE_LOCK},
    config::{provider_url, ProviderConfig, RunnerConfig, Secrets},
    error::RunnerError,
    proposal::{decode_proposal, proposal_schema},
    types::{ModelRequest, ModelResult, ModelUsage},
};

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
        Self::build(
            provider_url(&flat.base_url)?,
            &config.model,
            flat.max_output_tokens,
            flat.request_timeout_seconds,
            key,
        )
    }

    /// Test-only constructor for a plain-HTTP loopback server.
    #[cfg(test)]
    pub(crate) fn loopback(base: &str, model: &str, max_output_tokens: u32, timeout_seconds: u64, key: &str) -> Self {
        Self::build(Url::parse(base).expect("loopback URL"), model, max_output_tokens, timeout_seconds, key)
            .expect("loopback adapter")
    }

    #[tracing::instrument(level = "trace", skip_all)]
    fn build(base: Url, model: &str, max_output_tokens: u32, timeout_seconds: u64, key: &str) -> Result<Self, RunnerError> {
        let request_timeout = Duration::from_secs(timeout_seconds);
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
        let url = Url::parse(&format!("{}/chat/completions", base.as_str().trim_end_matches('/')))
            .map_err(|_| RunnerError::Config)?;
        Ok(Self { client, url, model: model.to_owned(), max_output_tokens, request_timeout, key: key.to_owned() })
    }

    #[tracing::instrument(level = "trace", skip_all)]
    async fn attempt(&self, body: &Value) -> Attempt {
        let response = match self.client.post(self.url.clone()).bearer_auth(&self.key).json(body).send().await {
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
    async fn infer(&self, request: ModelRequest, cancel: CancellationToken) -> Result<ModelResult, RunnerError> {
        if request.model != self.model || request.budget_usd.is_some() || request.prompt.len() > PROMPT_CAP {
            return Err(RunnerError::Config);
        }
        // One call in flight per process, whatever the provider allows.
        let _guard = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(RunnerError::Cancelled),
            guard = INFERENCE_LOCK.lock() => guard,
        };
        let body = json!({
            "model": self.model,
            "max_tokens": self.max_output_tokens,
            "messages": [{"role": "user", "content": request.prompt}],
            "response_format": {
                "type": "json_schema",
                "json_schema": {"name": "proposal", "strict": true, "schema": proposal_schema()},
            },
        });
        for attempt in 0..ATTEMPTS {
            let outcome = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(RunnerError::Cancelled),
                outcome = self.attempt(&body) => outcome,
            };
            match outcome {
                Attempt::Done(bytes) => return parse_completion(&bytes),
                Attempt::Fail(error) => return Err(error),
                Attempt::Retry(_) if attempt + 1 == ATTEMPTS => return Err(RunnerError::ProviderBusy),
                Attempt::Retry(after) => {
                    // 2 s, then 4 s, unless the provider names a wait.
                    let wait = after.unwrap_or(Duration::from_secs(2 << attempt)).min(RETRY_AFTER_CAP);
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

    #[cfg_attr(dylint_lib = "hyp_tracing", allow(uninstrumented_fn, reason = "trivial accessor or conversion: returns or maps a value, a span would record nothing new"))]
    fn deadline(&self) -> Duration {
        // Every attempt, both capped waits, and a margin for scheduling.
        self.request_timeout * ATTEMPTS + RETRY_AFTER_CAP * (ATTEMPTS - 1) + Duration::from_secs(10)
    }
}

#[tracing::instrument(level = "trace", skip_all)]
async fn read_capped(mut response: reqwest::Response) -> Result<Vec<u8>, RunnerError> {
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| RunnerError::ProviderHttp)? {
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
}
#[derive(Deserialize, Default)]
struct PromptDetails {
    #[serde(default)]
    cached_tokens: Option<u64>,
    #[serde(default)]
    created_cache_tokens: Option<u64>,
}

#[tracing::instrument(level = "trace", skip_all)]
fn parse_completion(bytes: &[u8]) -> Result<ModelResult, RunnerError> {
    let completion: Completion = serde_json::from_slice(bytes).map_err(|_| RunnerError::ProviderReply)?;
    let choice = completion.choices.into_iter().next().ok_or(RunnerError::ProviderReply)?;
    if choice.finish_reason.as_deref() != Some("stop") {
        return Err(RunnerError::Truncated);
    }
    let content = choice.message.content.ok_or(RunnerError::ProviderReply)?;
    let proposal = decode_proposal(content.as_bytes())?;
    let usage = completion.usage.unwrap_or_default();
    let details = usage.prompt_tokens_details.unwrap_or_default();
    Ok(ModelResult {
        proposal,
        usage: ModelUsage {
            input: usage.prompt_tokens,
            output: usage.completion_tokens,
            cache_creation: details.created_cache_tokens.unwrap_or(0),
            cache_read: details.cached_tokens.unwrap_or(0),
            cost_microusd: 0,
        },
    })
}

#[cfg(all(test, target_os = "linux"))]
#[path = "openai_tests.rs"]
mod tests;
```

In `claude.rs`, rename `static PROCESS_LOCK` to `pub(crate) static INFERENCE_LOCK` (update its uses and comment: "One inference at a time per process, across every adapter and preflight").

- [ ] **Step 4: Run**

Run: `tools/agentic/gate.sh narrow --lib investigator::openai` then `tools/agentic/gate.sh narrow --lib investigator::claude` (`cargo test` takes one filter)
Expected: PASS. If `.tls_backend_rustls()` refuses to build a client for a plain-HTTP loopback test, it doesn't matter: TLS is only used for `https` URLs.

- [ ] **Step 5: Commit**

```bash
tools/agentic/gate.sh fmt && tools/agentic/gate.sh lint
git add src/investigator
git commit -m "feat(maintenance): add the openai_compatible_flatrate adapter"
```

---

### Task 7: Choose the adapter by provider kind in the CLI

**Files:**
- Create: `src/investigator/adapter.rs`
- Modify: `src/investigator/mod.rs` (`pub mod adapter;`)
- Modify: `src/bin/okf-maintenance.rs` (`Production::Model`, `Secrets::from_env`)
- Test: `src/investigator/adapter.rs` (unit tests), `src/bin/okf-maintenance/tests.rs`

- [ ] **Step 1: Write the failing test** at the bottom of the new `adapter.rs`:

```rust
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wrong_kind_never_builds_the_other_adapter() {
        let flat: RunnerConfig = toml::from_str(r#"
            endpoint = "https://example.com/mcp"
            catalog = "c"
            model = "m"
            state_dir = "/tmp/m"
            allow_model_upload = true
            [provider]
            kind = "openai_compatible_flatrate"
            base_url = "https://gateway.example.com/v1"
        "#).unwrap();
        // SAFETY of the test: the variables are set for this process only.
        std::env::set_var("OKF_MAINTENANCE_TOKEN", "t");
        std::env::set_var("OKF_MAINTENANCE_PROVIDER_KEY", "k");
        let secrets = Secrets::from_env(&flat.provider).unwrap();
        assert!(matches!(ProviderAdapter::new(&flat, &secrets).unwrap(), ProviderAdapter::Flatrate(_)));
    }
}
```

If the crate's tests forbid `set_var` (edition or lint), build `Secrets` through a `#[cfg(test)] pub(crate) fn Secrets::for_tests(token, key)` added to `config.rs` instead.

- [ ] **Step 2: Run to see it fail**

Run: `tools/agentic/gate.sh narrow --lib investigator::adapter`
Expected: compile error.

- [ ] **Step 3: Implement `adapter.rs`:**

```rust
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
    /// Build the adapter `config.provider` names.
    ///
    /// # Errors
    /// `Config`, as the chosen adapter's constructor.
    #[tracing::instrument(level = "debug", skip_all)]
    pub fn new(config: &RunnerConfig, secrets: &Secrets) -> Result<Self, RunnerError> {
        Ok(match config.provider {
            ProviderConfig::ClaudeCli(_) => Self::Claude(ClaudeAdapter::new(config, secrets)?),
            ProviderConfig::OpenaiCompatibleFlatrate(_) => {
                Self::Flatrate(OpenAiCompatibleAdapter::new(config, secrets)?)
            }
        })
    }
}

impl Inference for ProviderAdapter {
    #[tracing::instrument(level = "trace", skip_all)]
    async fn infer(&self, request: ModelRequest, cancel: CancellationToken) -> Result<ModelResult, RunnerError> {
        match self {
            Self::Claude(adapter) => adapter.infer(request, cancel).await,
            Self::Flatrate(adapter) => adapter.infer(request, cancel).await,
        }
    }

    #[cfg_attr(dylint_lib = "hyp_tracing", allow(uninstrumented_fn, reason = "trivial accessor or conversion: returns or maps a value, a span would record nothing new"))]
    fn deadline(&self) -> Duration {
        match self {
            Self::Claude(adapter) => adapter.deadline(),
            Self::Flatrate(adapter) => adapter.deadline(),
        }
    }
}
```

- [ ] **Step 4: Wire the CLI.** In `src/bin/okf-maintenance.rs`: `type Model = ProviderAdapter;` and `ProviderAdapter::new(config, secrets)` in `Production::model`; `Secrets::from_env(&config.provider)` (done in Task 2). Update the `about` text of `Preflight` to "Read-only config, credential presence, provider readiness and MCP schema checks."

> **Corrected (issue #1323, 2026-12-14).** Task 7 shipped with these differences from the steps above. The Step 1 test is a unit test in `adapter.rs` named `a_wrong_kind_never_builds_the_other_adapter` and builds `Secrets` with `Secrets::for_test("t").with_provider_key("k")` (no `set_var`). It builds a flat-rate config with no Claude binary and a `claude_cli` config whose binary is the test executable, and checks that each adapter's constructor refuses the other kind (`ClaudeAdapter::new` on flat-rate and `OpenAiCompatibleAdapter::new` on `claude_cli`, both `Config`). Two more tests cover a bad key failing through the flat-rate adapter only, and `deadline()` following the chosen adapter. `ProviderAdapter::new` matches `&config.provider` (a public field; there is no `provider()` accessor on `RunnerConfig`). The CLI change is only `type Model = ProviderAdapter`, `ProviderAdapter::new` in `Production::model` and the `Preflight` help text; `Secrets::from_env(&config.provider)` and the Claude-less `preflight_cli_with_cancel` were already in place from Tasks 1 and 2. Tasks 10-12 use only `ProviderAdapter::new(&config, &secrets)` as planned; no edits needed there. Run the narrowed gate as `tools/agentic/gate.sh narrow --lib -- investigator::adapter`.

- [ ] **Step 5: Run**

Run: `tools/agentic/gate.sh narrow --lib investigator::adapter` and `tools/agentic/gate.sh narrow --bin okf-maintenance`
Expected: PASS.

- [ ] **Step 6: Commit**

```bash
tools/agentic/gate.sh fmt && tools/agentic/gate.sh lint
git add src/investigator src/bin
git commit -m "feat(maintenance): pick the inference adapter by provider kind"
```

---

### Task 8: `list_catalogs` as the tenth allowed tool, and a directory connection

**Files:**
- Modify: `src/investigator/types.rs` (`AllowedTool::ListCatalogs`, `name()` -> `"list_catalogs"`)
- Modify: `src/investigator/contract.rs` (`ALLOWED` to 10 entries, `arguments`, `result`, the capture test list, module doc "ten")
- Modify: `src/investigator/contract_tools.json` (regenerated)
- Modify: `src/investigator/client.rs` (`McpClient.catalog: Option<String>`, `connect_directory`, `list_catalogs`)
- Modify: `src/mcp/annotations.rs` only if its snapshot test lists the runner's tools by count (see line ~345)
- Test: `src/investigator/contract.rs` tests, `src/investigator/client_tests.rs`

- [ ] **Step 1: Write failing tests.** In `contract.rs` tests:

```rust
    #[test]
    fn list_catalogs_gets_no_catalog_argument() {
        let args = arguments(
            ToolRequest { tool: AllowedTool::ListCatalogs, args: json!({"after": "b"}) },
            "",
        )
        .unwrap();
        assert_eq!(Value::Object(args), json!({"after": "b"}));
    }
```

In `client_tests.rs`, following the file's existing loopback-server pattern (it serves scripted MCP replies to `McpClient::loopback`), add a test that a directory client pages through two `list_catalogs` pages (`next: "b"` then none), returns `a` (neither flag), `b` (`suspended: true`) and `c` (`unavailable: true`) for pages where `b` has a `suspended` object and `c` is named in `unavailable`, and that any non-`ListCatalogs` call on a directory client fails with `Contract` before sending anything. Add a test that a repeated `next` cursor fails with `Contract`.

- [ ] **Step 2: Run to see them fail**

Run: `tools/agentic/gate.sh narrow --lib investigator::contract` then `tools/agentic/gate.sh narrow --lib investigator::client` (`cargo test` takes one filter)
Expected: compile error, no `ListCatalogs`.

- [ ] **Step 3: The tool and its contract.** Add `ListCatalogs` to `AllowedTool` and `name()`. Set `ALLOWED: [AllowedTool; 10]` with `AllowedTool::ListCatalogs` last. In `arguments`, return early for it, before the catalog injection:

```rust
    if request.tool == AllowedTool::ListCatalogs {
        // Not a catalog-scoped tool: nothing to inject, and the server's
        // schema check below still applies.
        let root = Value::Object((*expected(request.tool).input_schema).clone());
        let schema = normalize(&root, &root, 0)?;
        check(&Value::Object(args.clone()), &schema, catalog)?;
        bounded(&args)?;
        return Ok(args);
    }
```

Read `check` and `result` to confirm neither compares a value with `catalog` for a schema that has no `catalog` property; if `result` does, skip that comparison for `ListCatalogs` the same way. Add `"list_catalogs"` to the capture test's list and regenerate the snapshot:

Run: `cargo test --lib investigator_contract_capture_fixture -- --ignored` (through `tools/agentic/gate.sh narrow --lib investigator_contract_capture_fixture -- --ignored`)
Expected: `src/investigator/contract_tools.json` gains a `list_catalogs` entry; `git diff --stat` shows only that file changed by the capture. If `normalize` refuses a keyword in the captured `list_catalogs` schema (the test `investigator_contract_matches_router` or `validate_tools` fails with `Contract`), add that keyword to `normalize`'s accepted list only if it is a plain JSON Schema keyword with no effect on matching (e.g. `default`), and say so in the commit message.

- [ ] **Step 4: The directory client.** In `client.rs`:

```rust
pub struct McpClient {
    service: RunningService<RoleClient, ()>,
    // `None` for a directory connection, which may only call list_catalogs.
    catalog: Option<String>,
    fatal: Arc<AtomicU8>,
}

/// A connection with no catalog, for `run-loop`'s catalog discovery.
/// It may call only `list_catalogs`.
#[tracing::instrument(level = "debug", skip_all)]
pub async fn connect_directory(endpoint: &str, secrets: &Secrets) -> Result<McpClient, RunnerError> {
    McpClient::open(endpoint, None, secrets.token()).await
}

/// One catalog the maintenance key reaches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirectoryEntry {
    /// The catalog id.
    pub name: String,
    /// Its owner team is suspended; the runner skips it.
    pub suspended: bool,
    /// Its store could not be reached for this listing (named in the page's
    /// `unavailable`); the runner skips it for this lap only.
    pub unavailable: bool,
}
```

Change `open(endpoint, catalog: Option<&str>, token)`: refuse `Some("")`/whitespace as before; store `catalog.map(str::to_owned)`. `connect` passes `Some(&config.catalog)`. The `loopback` test gate gains an `Option` too; update its callers in `client_tests.rs`. In `call`, before anything else:

```rust
        let catalog = match (&self.catalog, request.tool) {
            (_, AllowedTool::ListCatalogs) => self.catalog.clone().unwrap_or_default(),
            (Some(catalog), _) => catalog.clone(),
            (None, _) => return Err(RunnerError::Contract),
        };
```

and use `catalog` where `self.catalog` was used. Add the paging helper as an inherent method:

```rust
impl McpClient {
    /// Every catalog the key reaches, sorted by id, following `next` pages.
    ///
    /// # Errors
    /// `Contract` for a malformed page or a repeated cursor; otherwise as `call`.
    #[tracing::instrument(level = "debug", skip_all)]
    pub async fn list_catalogs(&mut self) -> Result<Vec<DirectoryEntry>, RunnerError> {
        #[derive(serde::Deserialize)]
        struct Page {
            catalogs: Vec<Entry>,
            #[serde(default)]
            next: Option<String>,
            #[serde(default)]
            unavailable: Vec<String>,
        }
        #[derive(serde::Deserialize)]
        struct Entry { name: String, #[serde(default)] suspended: Option<Value> }
        let mut entries = Vec::new();
        let mut after: Option<String> = None;
        let mut seen = HashSet::new();
        // 100 pages of 100 is 10,000 catalogs; more is treated as a broken server.
        for _ in 0..100 {
            let args = after.as_ref().map_or_else(|| json!({}), |a| json!({"after": a}));
            let value = self.call(ToolRequest { tool: AllowedTool::ListCatalogs, args }).await?;
            let page: Page = serde_json::from_value(value).map_err(|_| RunnerError::Contract)?;
            entries.extend(page.catalogs.into_iter().map(|e| DirectoryEntry {
                suspended: e.suspended.is_some_and(|s| !s.is_null()),
                unavailable: false,
                name: e.name,
            }));
            entries.extend(page.unavailable.into_iter().map(|name| DirectoryEntry {
                name,
                suspended: false,
                unavailable: true,
            }));
            match page.next {
                None => {
                    entries.sort_by(|a, b| a.name.cmp(&b.name));
                    entries.dedup_by(|a, b| a.name == b.name);
                    return Ok(entries);
                }
                Some(next) if seen.insert(next.clone()) => after = Some(next),
                Some(_) => return Err(RunnerError::Contract),
            }
        }
        Err(RunnerError::Contract)
    }
}
```

> **Corrected (issue #1324, 2026-12-13).** Where the code differs from the Task 8 sketches above, read `src/investigator/contract.rs` and `client.rs`:
> - `result` cannot reuse the catalog comparison: `list_catalogs`' own output has a `catalogs` field (the list itself), which `check` compared with `[catalog]`. `check` now takes `Option<&str>`, and `result` passes `None` for `ListCatalogs`. `arguments` returns early for it, as sketched; the server's input schema has no `catalog`, `catalogs` or `changeset` property, so a request naming one fails the schema check.
> - `McpClient::loopback` keeps its `&str` catalog; the test gate gains a separate `loopback_directory(endpoint, token)` instead of an `Option` parameter, so no existing caller changed. `open` takes `Option<&str>`.
> - `connect_directory(endpoint: &str, secrets: &Secrets)` takes the endpoint, not a config (Task 11's `client::connect_directory(config.endpoint(), secrets)` matches). `DirectoryEntry` and `McpClient::list_catalogs` are as sketched.
> - The `ALLOWED` list feeds the preflight, so every runner connection now also requires the server to list `list_catalogs`. No other tool list needed a change; `src/mcp/annotations.rs` needed no edit.
> - Tests added: `list_catalogs_gets_no_catalog_argument`, `list_catalogs_is_read_only_and_its_listing_is_not_one_catalog` (contract.rs); `directory_client_pages_and_flags_catalogs`, `directory_client_refuses_a_repeated_cursor`, `directory_client_cannot_call_any_other_tool`, `directory_client_rejects_a_catalog_argument_and_a_bad_page` (client_tests.rs), plus a directory step in the real-server test.

- [ ] **Step 5: Run**

Run: `tools/agentic/gate.sh narrow --lib investigator::` then `tools/agentic/gate.sh narrow --lib mcp::annotations`
Expected: PASS.

- [ ] **Step 6: Full gate and commit**

```bash
tools/agentic/gate.sh fmt && tools/agentic/gate.sh lint && tools/agentic/gate.sh test
git add src/investigator src/mcp
git commit -m "feat(maintenance): let the runner list catalogs through a directory connection"
```

---

### Task 9: Loop state on disk

**Files:**
- Create: `src/investigator/loop_state.rs`
- Modify: `src/investigator/journal.rs` (visibility of `linux` helpers; extract `take_lock`)
- Modify: `src/investigator/mod.rs` (`pub mod loop_state;`)
- Test: `src/investigator/loop_state.rs` (`#[cfg(all(test, target_os = "linux"))] mod tests`)

Layout (spec Section 3): `state_dir/lock` (the same lock `run-once`'s `JournalStore` takes, so the two never share a `state_dir`), `state_dir/cursor`, `state_dir/catalogs/<sha256 hex of catalog id>/` (one `JournalStore` each).

- [ ] **Step 1: Write failing tests** in `loop_state.rs`:

```rust
#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn root() -> tempfile::TempDir {
        // /var/tmp, like the journal tests: /tmp may be world-writable without
        // the sticky owner rules the trusted-ancestor check wants.
        tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir_in("/var/tmp")
            .unwrap()
    }

    #[test]
    fn cursor_round_trips_and_starts_empty() {
        let dir = root();
        let state = LoopState::open(&dir.path().join("state")).unwrap();
        assert_eq!(state.cursor().unwrap(), None);
        state.set_cursor("beta").unwrap();
        assert_eq!(state.cursor().unwrap().as_deref(), Some("beta"));
    }

    #[test]
    fn a_second_loop_is_busy() {
        let dir = root();
        let _first = LoopState::open(&dir.path().join("state")).unwrap();
        assert_eq!(LoopState::open(&dir.path().join("state")).err(), Some(RunnerError::Busy));
    }

    #[test]
    fn catalog_dirs_are_hashed_and_private() {
        let dir = root();
        let state = LoopState::open(&dir.path().join("state")).unwrap();
        let path = state.catalog_dir("../x").unwrap();
        assert_eq!(path.parent().unwrap(), dir.path().join("state/catalogs"));
        assert_eq!(path.file_name().unwrap().len(), 64);
        let mode = std::fs::metadata(dir.path().join("state/catalogs")).unwrap().permissions().mode();
        assert_eq!(mode & 0o7777, 0o700);
    }

    #[test]
    fn refuses_an_unfinished_legacy_journal_and_accepts_a_finished_one() {
        let dir = root();
        let state_dir = dir.path().join("state");
        std::fs::create_dir(&state_dir).unwrap();
        std::fs::set_permissions(&state_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let journal = |terminal: bool| serde_json::json!({
            "schema_version": 1,
            "binding": {"origin": "https://example.com", "endpoint": "https://example.com/mcp",
                        "catalog": "legacy", "credential_sha256": "00"},
            "run_id": null, "leases": [], "work": [], "pending": null, "receipts": [],
            "invocations": 0, "reserved_microusd": 0,
            "usage": {"input":0,"output":0,"cache_creation":0,"cache_read":0,"cost_microusd":0},
            "accounting_known": true, "terminal": terminal
        });
        let path = state_dir.join("journal.json");
        std::fs::write(&path, journal(false).to_string()).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(LoopState::open(&state_dir).err(), Some(RunnerError::Journal));
        std::fs::write(&path, journal(true).to_string()).unwrap();
        LoopState::open(&state_dir).unwrap();
    }

    fn binding(catalog: &str) -> crate::investigator::types::Binding {
        crate::investigator::types::Binding {
            origin: "https://example.com".into(),
            endpoint: format!("https://example.com/mcp?catalog={catalog}"),
            catalog: catalog.into(),
            credential_sha256: "a".repeat(64),
        }
    }

    // Write a journal file directly (mode 0600), bypassing JournalStore's
    // transition rules: these tests only need its contents on disk.
    fn write_journal(dir: &Path, catalog: &str, run_id: Option<&str>, terminal: bool) {
        let mut journal = Journal::new(binding(catalog));
        journal.run_id = run_id.map(str::to_owned);
        journal.terminal = terminal;
        save(dir, &journal);
    }

    fn save(dir: &Path, journal: &Journal) {
        let path = dir.join("journal.json");
        std::fs::write(&path, serde_json::to_string(journal).unwrap()).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }

    #[test]
    fn lists_catalogs_with_unfinished_journals() {
        // Arrange
        let dir = root();
        let state = LoopState::open(&dir.path().join("state")).unwrap();
        write_journal(&state.catalog_dir("alpha").unwrap(), "alpha", Some("run-1"), false);
        write_journal(&state.catalog_dir("done").unwrap(), "done", Some("run-2"), true);
        write_journal(&state.catalog_dir("fresh").unwrap(), "fresh", None, false);
        state.catalog_dir("beta").unwrap();
        // Act / Assert
        assert_eq!(
            state.scan().unwrap(),
            JournalScan { unresolved: vec!["alpha".to_string()], damaged: 0 }
        );
    }

    #[test]
    fn unfinished_reads_only_that_catalogs_journal() {
        // Arrange
        let dir = root();
        let state = LoopState::open(&dir.path().join("state")).unwrap();
        write_journal(&state.catalog_dir("alpha").unwrap(), "alpha", Some("run-1"), false);
        write_journal(&state.catalog_dir("done").unwrap(), "done", Some("run-2"), true);
        write_journal(&state.catalog_dir("moved").unwrap(), "other", Some("run-3"), false);
        // Act / Assert
        assert_eq!(state.unfinished("alpha"), Ok(true));
        assert_eq!(state.unfinished("done"), Ok(false));
        assert_eq!(state.unfinished("never-served"), Ok(false));
        assert_eq!(state.unfinished("moved"), Err(RunnerError::Journal));
    }

    #[test]
    fn an_unacknowledged_claim_is_unfinished_even_without_a_run_id() {
        // Arrange: the claim reached the server but its response was lost,
        // and the catalog is no longer listed (the scan never consults the
        // listing; the loop puts unresolved journals first, listed or not).
        use crate::investigator::{journal::PendingMutation, types::{AllowedTool, ToolRequest}};
        let dir = root();
        let state = LoopState::open(&dir.path().join("state")).unwrap();
        let mut journal = Journal::new(binding("gone"));
        journal.pending = Some(PendingMutation {
            request_id: "request-1".into(),
            request: ToolRequest { tool: AllowedTool::Claim, args: serde_json::json!({}) },
        });
        save(&state.catalog_dir("gone").unwrap(), &journal);
        // Act / Assert
        assert_eq!(
            state.scan().unwrap(),
            JournalScan { unresolved: vec!["gone".to_string()], damaged: 0 }
        );
    }

    #[test]
    fn a_damaged_journal_is_counted_left_alone_and_does_not_hide_the_others() {
        // Arrange: one unparsable journal, one bound to another catalog, and
        // one healthy unfinished journal.
        let dir = root();
        let state = LoopState::open(&dir.path().join("state")).unwrap();
        let broken = state.catalog_dir("broken").unwrap().join("journal.json");
        std::fs::write(&broken, "{not json").unwrap();
        std::fs::set_permissions(&broken, std::fs::Permissions::from_mode(0o600)).unwrap();
        write_journal(&state.catalog_dir("moved").unwrap(), "other", Some("run-1"), false);
        write_journal(&state.catalog_dir("alpha").unwrap(), "alpha", Some("run-2"), false);
        // Act
        let scan = state.scan().unwrap();
        // Assert: the healthy journal is still found; the damaged ones are
        // counted and their files are unchanged.
        assert_eq!(scan, JournalScan { unresolved: vec!["alpha".to_string()], damaged: 2 });
        assert_eq!(std::fs::read_to_string(&broken).unwrap(), "{not json");
    }
}
```

- [ ] **Step 2: Run to see them fail**

Run: `tools/agentic/gate.sh narrow --lib investigator::loop_state`
Expected: compile error.

- [ ] **Step 3: Share the journal helpers.** In `journal.rs`'s `linux` module, change these to `pub(in crate::investigator)`: `parse_uid`, `private_metadata`, `anchored`, `state_directory`, `private_file`. Extract the lock-taking block of `JournalStore::open` (from `let lock_path = anchored(&directory, "lock");` through the `try_lock` mapping) into:

```rust
    /// Create or open `directory/lock` (private, no symlinks) and take an
    /// exclusive advisory lock on it. `Busy` when another process holds it.
    #[tracing::instrument(level = "trace", skip_all)]
    pub(in crate::investigator) fn take_lock(directory: &File, uid: u32) -> Result<File, RunnerError> {
        // ... the extracted code, returning `lock` ...
    }
```

and call it from `JournalStore::open`. Below the `cfg` re-exports at the top of `journal.rs`, add:

```rust
#[cfg(target_os = "linux")]
pub(in crate::investigator) use linux::{anchored, parse_uid, private_file, private_metadata, state_directory, take_lock};
```

(remove the old test-only `use linux::{parse_uid, private_metadata};` if it now duplicates).

- [ ] **Step 4: Implement `loop_state.rs`:**

```rust
//! `run-loop`'s own state: the loop lock, the cursor, and one journal
//! directory per catalog. Journals themselves stay in `JournalStore`.

use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use super::{error::RunnerError, journal::Journal};

/// The loop's lock and state root. Dropping it releases the lock.
#[cfg(target_os = "linux")]
pub struct LoopState {
    directory: std::fs::File,
    _lock: std::fs::File,
    root: PathBuf,
    uid: u32,
}

#[cfg(target_os = "linux")]
impl LoopState {
    /// Open (creating if needed) `state_dir`, take its lock, refuse an
    /// unfinished `run-once` journal there, and create `catalogs/`.
    ///
    /// # Errors
    /// `Busy` when another loop or `run-once` holds the lock; `Journal` for an
    /// unfinished legacy journal; `Permission` for unsafe ownership or modes.
    #[tracing::instrument(level = "debug", skip_all)]
    pub fn open(state_dir: &Path) -> Result<Self, RunnerError> {
        use super::journal::{anchored, parse_uid, private_file, private_metadata, state_directory, take_lock};
        let status = std::fs::read_to_string("/proc/self/status").map_err(|_| RunnerError::Permission)?;
        let uid = parse_uid(&status)?;
        let directory = state_directory(state_dir, true, uid)?;
        private_metadata(&directory.metadata().map_err(|_| RunnerError::Io)?, true, uid)?;
        let lock = take_lock(&directory, uid)?;
        if let Some(file) = private_file(&anchored(&directory, "journal.json"), uid)? {
            let legacy: Journal = serde_json::from_reader(file).map_err(|_| RunnerError::Journal)?;
            if !legacy.terminal {
                // Finish it with run-once; never move or delete a journal.
                return Err(RunnerError::Journal);
            }
        }
        state_directory(&state_dir.join("catalogs"), true, uid)?;
        Ok(Self { directory, _lock: lock, root: state_dir.to_owned(), uid })
    }

    /// The journal directory of `catalog`: `catalogs/<sha256 hex of the id>`.
    /// Created (0700) if missing.
    #[tracing::instrument(level = "debug", skip_all)]
    pub fn catalog_dir(&self, catalog: &str) -> Result<PathBuf, RunnerError> {
        let path = self.root.join("catalogs").join(hex_sha256(catalog));
        super::journal::state_directory(&path, true, self.uid)?;
        Ok(path)
    }

    /// The last catalog served, if any.
    #[tracing::instrument(level = "debug", skip_all)]
    pub fn cursor(&self) -> Result<Option<String>, RunnerError> {
        use std::io::Read;
        let Some(mut file) = super::journal::private_file(&super::journal::anchored(&self.directory, "cursor"), self.uid)? else {
            return Ok(None);
        };
        let mut text = String::new();
        // Catalog ids are short; 4 KiB is far above any valid one.
        (&mut file).take(4_096).read_to_string(&mut text).map_err(|_| RunnerError::Io)?;
        Ok(Some(text).filter(|t| !t.is_empty()))
    }

    /// Record `catalog` as the last served, atomically (temp file, fsync, rename, dir fsync).
    #[tracing::instrument(level = "debug", skip_all)]
    pub fn set_cursor(&self, catalog: &str) -> Result<(), RunnerError> {
        use std::io::Write;
        use super::journal::anchored;
        let mut temporary = tempfile::Builder::new()
            .prefix(".cursor-")
            .permissions(std::os::unix::fs::PermissionsExt::from_mode(0o600))
            .tempfile_in(anchored(&self.directory, ""))
            .map_err(|_| RunnerError::Io)?;
        temporary.write_all(catalog.as_bytes()).map_err(|_| RunnerError::Io)?;
        temporary.as_file().sync_all().map_err(|_| RunnerError::Io)?;
        temporary.persist(anchored(&self.directory, "cursor")).map_err(|_| RunnerError::Io)?;
        self.directory.sync_all().map_err(|_| RunnerError::Io)
    }

    /// Scan the per-catalog journals. A journal is unfinished when it is not
    /// terminal and either names a run or holds a pending mutation: a claim
    /// whose response was lost leaves `pending` set with no `run_id`, and only
    /// that catalog's own recovery can settle it, listed or not.
    /// A directory whose journal cannot be
    /// read, does not parse, or names a catalog that does not hash to the
    /// directory is counted in `damaged` and left untouched; it never hides
    /// the other catalogs. (That catalog's own turn fails when `JournalStore`
    /// refuses the same file, and the loop sets the catalog aside.)
    ///
    /// # Errors
    /// `Io` only when `catalogs/` itself cannot be listed.
    #[tracing::instrument(level = "debug", skip_all)]
    pub fn scan(&self) -> Result<JournalScan, RunnerError> {
        let mut scan = JournalScan::default();
        let entries = std::fs::read_dir(self.root.join("catalogs")).map_err(|_| RunnerError::Io)?;
        for entry in entries {
            // `Ok(None)`: no journal yet. `Err`: damaged, counted below.
            match self.read_entry(entry) {
                Ok(Some(journal)) if unfinished_journal(&journal) => {
                    scan.unresolved.push(journal.binding.catalog);
                }
                Ok(_) => {}
                Err(_) => scan.damaged += 1,
            }
        }
        scan.unresolved.sort();
        Ok(scan)
    }

    /// Whether `catalog`'s own journal is unfinished: one file read, for the
    /// loop's after-turn check (a full `scan` per turn would make a lap
    /// O(N^2) journal reads). No journal yet is `false`.
    ///
    /// # Errors
    /// `Journal` when the file does not parse or is bound to another
    /// catalog; `Io` when it cannot be read.
    #[tracing::instrument(level = "debug", skip_all)]
    pub fn unfinished(&self, catalog: &str) -> Result<bool, RunnerError> {
        let path = self.root.join("catalogs").join(hex_sha256(catalog)).join("journal.json");
        let Some(file) = super::journal::private_file(&path, self.uid)? else {
            return Ok(false);
        };
        let journal: Journal = serde_json::from_reader(file).map_err(|_| RunnerError::Journal)?;
        if journal.binding.catalog != catalog {
            return Err(RunnerError::Journal);
        }
        Ok(unfinished_journal(&journal))
    }

    // One `catalogs/` entry's journal, checked against the directory name.
    #[tracing::instrument(level = "trace", skip_all)]
    fn read_entry(&self, entry: std::io::Result<std::fs::DirEntry>) -> Result<Option<Journal>, RunnerError> {
        let entry = entry.map_err(|_| RunnerError::Io)?;
        let name = entry.file_name().into_string().map_err(|_| RunnerError::Journal)?;
        let Some(file) = super::journal::private_file(&entry.path().join("journal.json"), self.uid)? else {
            return Ok(None);
        };
        let journal: Journal = serde_json::from_reader(file).map_err(|_| RunnerError::Journal)?;
        if hex_sha256(&journal.binding.catalog) != name {
            return Err(RunnerError::Journal);
        }
        Ok(Some(journal))
    }
}

/// What a scan of the per-catalog journal directories found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct JournalScan {
    /// Catalogs whose journals hold an unfinished run, sorted by id.
    pub unresolved: Vec<String>,
    /// Directories whose journal is unreadable, unparsable or bound to
    /// another catalog. Never modified by the loop.
    pub damaged: usize,
}

/// Unsupported platform: `run-loop` fails before touching any state.
#[cfg(not(target_os = "linux"))]
pub struct LoopState;
#[cfg(not(target_os = "linux"))]
impl LoopState {
    pub fn open(_: &Path) -> Result<Self, RunnerError> { Err(RunnerError::Config) }
    pub fn catalog_dir(&self, _: &str) -> Result<PathBuf, RunnerError> { Err(RunnerError::Config) }
    pub fn cursor(&self) -> Result<Option<String>, RunnerError> { Err(RunnerError::Config) }
    pub fn set_cursor(&self, _: &str) -> Result<(), RunnerError> { Err(RunnerError::Config) }
    pub fn scan(&self) -> Result<JournalScan, RunnerError> { Err(RunnerError::Config) }
    pub fn unfinished(&self, _: &str) -> Result<bool, RunnerError> { Err(RunnerError::Config) }
}

// Not terminal, and either naming a run or holding a pending mutation (a
// claim whose response was lost has no run id yet).
#[cfg_attr(dylint_lib = "hyp_tracing", allow(uninstrumented_fn, reason = "per-element predicate: a pure check called per journal"))]
fn unfinished_journal(journal: &Journal) -> bool {
    !journal.terminal && (journal.run_id.is_some() || journal.pending.is_some())
}

#[tracing::instrument(level = "trace", skip_all)]
fn hex_sha256(value: &str) -> String {
    Sha256::digest(value.as_bytes()).iter().map(|byte| format!("{byte:02x}")).collect()
}
```

`Journal`'s fields `binding`, `run_id` and `terminal` are already `pub`. Reading `journal.json` through `entry.path()` is safe here because `private_file` checks the final file with `O_NOFOLLOW`-equivalent rules and `catalogs/` was opened through `state_directory`; if `private_file` requires an anchored path, open each entry with `state_directory(&entry.path(), false, self.uid)` first and use `anchored(&dir, "journal.json")`.

- [ ] **Step 5: Run**

Run: `tools/agentic/gate.sh narrow --lib investigator::loop_state` then `tools/agentic/gate.sh narrow --lib investigator::journal` (`cargo test` takes one filter)
Expected: PASS.

> **Corrected (issue #1325, 2026-12-14).** `src/investigator/loop_state.rs` ships as the code above, rustfmt-formatted, and its eight tests pass unchanged. The journal change differs from Step 3 in two small ways: `take_lock` takes `directory: &File` and so calls `anchored(directory, "lock")` (the extracted block's `&directory` is a needless borrow under clippy), and the `cfg` re-export in `journal.rs` is one `pub(in crate::investigator) use linux::{anchored, parse_uid, private_file, private_metadata, state_directory, take_lock};` that replaces the test-only `use linux::{parse_uid, private_metadata};`. The `LoopState` API that Tasks 10 and 11 call (`open`, `catalog_dir`, `cursor`, `set_cursor`, `scan`, `unfinished`, `JournalScan { unresolved, damaged }`) is unchanged, so no later task needed editing.

> **Corrected (issue #1658, 2026-12-14).** The design (Recovery) says a rotated maintenance key makes only catalogs with *unfinished* journals refuse, but Task 9 left `Journal::validate` refusing every binding difference, so after a rotation every finished catalog failed with `journal`. `JournalStore::open` now calls a private `rebind_rotated_credential` before `load`: a journal whose binding differs only in `credential_sha256` (origin, endpoint and catalog equal, compared field by field in `only_credential_differs`) and that is not unfinished by `loop_state::unfinished_journal` (now `pub(super)`, the same predicate `scan` uses) is validated under its own binding, given the new binding, validated again, checked with `follows`, and written with the same atomic 0600 write as `save` (the shared private `persist`), under the lock `open` holds. It logs one line with no credential or hash. Everything else is unchanged: an unfinished journal, or any origin, endpoint or catalog difference, still refuses with `Journal`. The same applies to the legacy `run-once` journal at the state root, which `run-once` opens through `JournalStore`. Task 12's key-rotation docs (finish unfinished journals with the old key first) stay correct; they can add that finished catalogs need nothing.

- [ ] **Step 6: Commit**

```bash
tools/agentic/gate.sh fmt && tools/agentic/gate.sh lint
git add src/investigator
git commit -m "feat(maintenance): add run-loop state with per-catalog journal directories"
```

---

### Task 10: The loop controller

**Files:**
- Create: `src/investigator/runloop.rs`
- Modify: `src/investigator/mod.rs` (`pub mod runloop;`)
- Test: `src/investigator/runloop_tests.rs` (new, `#[path]` module)

The controller knows nothing about MCP, journals on disk or adapters: it talks to a `Turns` implementation (production one in Task 11, a fake in tests) and a `Cursor`.

- [ ] **Step 1: Write the failing tests** in `src/investigator/runloop_tests.rs`:

```rust
use std::{collections::VecDeque, sync::{Arc, Mutex}, time::Duration};

use tokio_util::sync::CancellationToken;

use super::*;
use crate::investigator::{
    client::DirectoryEntry, config::LoopSettings, error::RunnerError, loop_state::JournalScan,
    types::RunSummary,
};

fn summary(reason: &str, run: bool) -> RunSummary {
    RunSummary {
        run_id: run.then(|| "run".into()), reported: u32::from(run), inconclusive: 0,
        failed: 0, skipped: 0, invocations: u32::from(run), accounting_known: true, reason: reason.into(),
    }
}

#[derive(Default)]
struct Fake {
    listed: Vec<DirectoryEntry>,
    unresolved: Vec<String>,
    damaged: usize,
    // Scripted results per catalog; an empty script means "no work".
    results: std::collections::HashMap<String, VecDeque<Result<RunSummary, RunnerError>>>,
    turns: Arc<Mutex<Vec<String>>>,
    cursor: Option<String>,
    cancel_after: Option<usize>,
    cancel: CancellationToken,
    // The directory call never returns (a hung server).
    hang_listing: bool,
    // After this many turns, every listed catalog becomes unsuspended.
    unsuspend_after: Option<usize>,
    // Catalogs whose journal stays unfinished after each of their turns.
    stuck: Vec<String>,
    // When each turn started (paused clock).
    times: Arc<Mutex<Vec<tokio::time::Instant>>>,
    // How many full journal scans the loop asked for.
    scans: std::cell::Cell<usize>,
}

impl Turns for Fake {
    async fn catalogs(&mut self) -> Result<Vec<DirectoryEntry>, RunnerError> {
        if self.hang_listing { std::future::pending::<()>().await; }
        Ok(self.listed.clone())
    }
    fn journals(&self) -> Result<JournalScan, RunnerError> {
        self.scans.set(self.scans.get() + 1);
        Ok(JournalScan { unresolved: self.unresolved.clone(), damaged: self.damaged })
    }
    fn unfinished(&self, catalog: &str) -> Result<bool, RunnerError> {
        Ok(self.unresolved.iter().any(|c| c == catalog))
    }
    async fn turn(&mut self, catalog: &str, _: CancellationToken) -> Result<RunSummary, RunnerError> {
        let mut turns = self.turns.lock().unwrap();
        turns.push(catalog.to_owned());
        if self.cancel_after == Some(turns.len()) { self.cancel.cancel(); }
        if self.unsuspend_after == Some(turns.len()) {
            self.listed.iter_mut().for_each(|entry| entry.suspended = false);
        }
        self.times.lock().unwrap().push(tokio::time::Instant::now());
        if !self.stuck.contains(&catalog.to_owned()) {
            self.unresolved.retain(|c| c != catalog);
        }
        self.results.get_mut(catalog).and_then(VecDeque::pop_front).unwrap_or_else(|| Ok(summary("empty", false)))
    }
    fn cursor(&self) -> Result<Option<String>, RunnerError> { Ok(self.cursor.clone()) }
    fn set_cursor(&mut self, catalog: &str) -> Result<(), RunnerError> { self.cursor = Some(catalog.into()); Ok(()) }
}

fn entry(name: &str, suspended: bool) -> DirectoryEntry {
    DirectoryEntry { name: name.into(), suspended, unavailable: false }
}
fn down(name: &str) -> DirectoryEntry {
    DirectoryEntry { name: name.into(), suspended: false, unavailable: true }
}
fn settings() -> LoopSettings { LoopSettings { idle_min_seconds: 60, idle_max_seconds: 240 } }

#[tokio::test(start_paused = true)]
async fn goes_round_robin_after_the_cursor_and_skips_suspended() {
    let cancel = CancellationToken::new();
    let mut fake = Fake {
        listed: vec![entry("a", false), entry("b", true), entry("c", false), entry("d", false)],
        cursor: Some("c".into()),
        cancel_after: Some(6),
        cancel: cancel.clone(),
        ..Fake::default()
    };
    run_loop(&settings(), &mut fake, cancel).await.unwrap();
    assert_eq!(*fake.turns.lock().unwrap(), ["d", "a", "c", "d", "a", "c"]);
    assert_eq!(fake.cursor.as_deref(), Some("c"));
}

#[tokio::test(start_paused = true)]
async fn unresolved_journals_go_first_even_when_unlisted() {
    let cancel = CancellationToken::new();
    let mut fake = Fake {
        listed: vec![entry("a", false), entry("b", false)],
        unresolved: vec!["b".into(), "gone".into()],
        cancel_after: Some(3),
        cancel: cancel.clone(),
        ..Fake::default()
    };
    run_loop(&settings(), &mut fake, cancel).await.unwrap();
    assert_eq!(*fake.turns.lock().unwrap(), ["b", "gone", "a"]);
}

#[tokio::test(start_paused = true)]
async fn an_unavailable_store_is_skipped_for_the_lap_even_with_an_unfinished_journal() {
    let cancel = CancellationToken::new();
    let mut fake = Fake {
        listed: vec![entry("a", false), down("b")],
        unresolved: vec!["b".into()],
        cancel_after: Some(2),
        cancel: cancel.clone(),
        ..Fake::default()
    };
    run_loop(&settings(), &mut fake, cancel).await.unwrap();
    // "b" is neither turned nor set aside: it is tried again once listed.
    assert_eq!(*fake.turns.lock().unwrap(), ["a", "a"]);
}

#[tokio::test(start_paused = true)]
async fn a_suspended_catalog_with_an_unfinished_journal_waits_for_unsuspension() {
    let cancel = CancellationToken::new();
    let mut fake = Fake {
        listed: vec![entry("a", false), entry("b", true)],
        unresolved: vec!["b".into()],
        unsuspend_after: Some(2),
        cancel_after: Some(4),
        cancel: cancel.clone(),
        ..Fake::default()
    };
    run_loop(&settings(), &mut fake, cancel).await.unwrap();
    // Two laps skip suspended "b" (no turn, so no failure toward set-aside);
    // once the listing shows it active, its journal goes first.
    assert_eq!(*fake.turns.lock().unwrap(), ["a", "a", "b", "a"]);
}

#[tokio::test(start_paused = true)]
async fn idle_laps_back_off_doubling_to_the_cap_and_reset_on_work() {
    let cancel = CancellationToken::new();
    let mut fake = Fake { listed: vec![entry("a", false)], cancel: cancel.clone(), ..Fake::default() };
    // Laps 1-4 idle, lap 5 works, lap 6 idle.
    fake.results.insert("a".into(), VecDeque::from(vec![
        Ok(summary("empty", false)), Ok(summary("empty", false)), Ok(summary("empty", false)),
        Ok(summary("empty", false)), Ok(summary("completed", true)), Ok(summary("empty", false)),
    ]));
    fake.cancel_after = Some(6);
    let started = tokio::time::Instant::now();
    run_loop(&settings(), &mut fake, cancel).await.unwrap();
    // Sleeps after laps 1-4: 60 + 120 + 240 + 240 (capped); none after lap 5.
    // Lap 6 is cancelled during its turn, so no sleep follows it.
    assert_eq!(started.elapsed(), Duration::from_secs(660));
}

#[tokio::test(start_paused = true)]
async fn a_journal_failure_sets_only_that_catalog_aside() {
    let cancel = CancellationToken::new();
    let mut fake = Fake { listed: vec![entry("a", false), entry("b", false)], cancel: cancel.clone(), ..Fake::default() };
    fake.results.insert("a".into(), VecDeque::from(vec![Err(RunnerError::Journal)]));
    fake.cancel_after = Some(4);
    run_loop(&settings(), &mut fake, cancel).await.unwrap();
    assert_eq!(*fake.turns.lock().unwrap(), ["a", "b", "b", "b"]);
}

#[tokio::test(start_paused = true)]
async fn a_busy_provider_ends_the_lap_and_backs_off() {
    let cancel = CancellationToken::new();
    let mut fake = Fake { listed: vec![entry("a", false), entry("b", false)], cancel: cancel.clone(), ..Fake::default() };
    fake.results.insert("a".into(), VecDeque::from(vec![Ok(summary("provider_busy", true))]));
    fake.cancel_after = Some(2);
    let started = tokio::time::Instant::now();
    run_loop(&settings(), &mut fake, cancel).await.unwrap();
    // "b" is not tried in the busy lap; the next lap starts after the backoff.
    assert_eq!(*fake.turns.lock().unwrap(), ["a", "b"]);
    assert_eq!(started.elapsed(), Duration::from_secs(60));
}

#[tokio::test(start_paused = true)]
async fn a_lap_of_set_aside_catalogs_is_idle() {
    let cancel = CancellationToken::new();
    let mut fake = Fake { listed: vec![entry("a", false)], cancel: cancel.clone(), ..Fake::default() };
    fake.results.insert("a".into(), VecDeque::from(vec![Err(RunnerError::Journal)]));
    let stopper = cancel.clone();
    tokio::spawn(async move { tokio::time::sleep(Duration::from_secs(1_000)).await; stopper.cancel() });
    run_loop(&settings(), &mut fake, cancel).await.unwrap();
    // One turn, then only idle laps: no busy spin.
    assert_eq!(fake.turns.lock().unwrap().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_damaged_journal_never_stops_healthy_catalogs() {
    // "a" has the damaged journal: the scan counts it and its own turn fails
    // on the journal, as JournalStore would. "b" keeps getting turns.
    let cancel = CancellationToken::new();
    let mut fake = Fake {
        listed: vec![entry("a", false), entry("b", false)],
        damaged: 1,
        cancel_after: Some(3),
        cancel: cancel.clone(),
        ..Fake::default()
    };
    fake.results.insert("a".into(), VecDeque::from(vec![Err(RunnerError::Journal)]));
    run_loop(&settings(), &mut fake, cancel).await.unwrap();
    assert_eq!(*fake.turns.lock().unwrap(), ["a", "b", "b"]);
}

#[tokio::test(start_paused = true)]
async fn a_refused_recovery_is_not_progress_and_is_set_aside_after_three_turns() {
    // An unfinished run whose catalog now refuses access: every turn returns
    // the old run id and invocation count with reason "permission".
    let cancel = CancellationToken::new();
    let mut fake = Fake {
        listed: vec![entry("a", false)],
        unresolved: vec![],
        cancel: cancel.clone(),
        ..Fake::default()
    };
    fake.results.insert("a".into(), VecDeque::from(vec![
        Ok(summary("permission", true)), Ok(summary("permission", true)), Ok(summary("permission", true)),
    ]));
    let stopper = cancel.clone();
    tokio::spawn(async move { tokio::time::sleep(Duration::from_secs(10_000)).await; stopper.cancel() });
    let started = tokio::time::Instant::now();
    run_loop(&settings(), &mut fake, cancel).await.unwrap();
    // Three turns, each followed by a backoff (60, 120, 240), never an
    // immediate retry; then the catalog is set aside and only idle laps remain.
    assert_eq!(fake.turns.lock().unwrap().len(), 3);
    assert_eq!(started.elapsed(), Duration::from_secs(10_000));
}

#[tokio::test(start_paused = true)]
async fn a_budget_summary_with_an_unfinished_journal_is_not_progress() {
    // A budget-stopped run whose close failed: every recovery reports the
    // stored stop reason "budget", but the journal stays unfinished.
    let cancel = CancellationToken::new();
    let mut fake = Fake {
        listed: vec![entry("a", false)],
        unresolved: vec!["a".into()],
        stuck: vec!["a".into()],
        cancel: cancel.clone(),
        ..Fake::default()
    };
    fake.results.insert("a".into(), VecDeque::from(vec![
        Ok(summary("budget", true)), Ok(summary("budget", true)), Ok(summary("budget", true)),
    ]));
    let stopper = cancel.clone();
    tokio::spawn(async move { tokio::time::sleep(Duration::from_secs(10_000)).await; stopper.cancel() });
    run_loop(&settings(), &mut fake, cancel).await.unwrap();
    // Three turns spaced by the backoff (60 s, then 120 s), never an
    // immediate retry; then "a" is set aside and is not turned again.
    let times = fake.times.lock().unwrap();
    assert_eq!(times.len(), 3);
    assert_eq!(times[1] - times[0], Duration::from_secs(60));
    assert_eq!(times[2] - times[1], Duration::from_secs(120));
}

#[tokio::test(start_paused = true)]
async fn a_lap_of_working_catalogs_scans_the_journals_once() {
    let cancel = CancellationToken::new();
    let mut fake = Fake {
        listed: vec![entry("a", false), entry("b", false), entry("c", false)],
        cancel_after: Some(3),
        cancel: cancel.clone(),
        ..Fake::default()
    };
    for name in ["a", "b", "c"] {
        fake.results.insert(name.into(), VecDeque::from(vec![Ok(summary("completed", true))]));
    }
    run_loop(&settings(), &mut fake, cancel).await.unwrap();
    // Three completed turns in one lap: one scan (lap order), and the
    // after-turn checks use the per-catalog read.
    assert_eq!(fake.turns.lock().unwrap().len(), 3);
    assert_eq!(fake.scans.get(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_budget_summary_with_a_finished_journal_is_progress() {
    // The same reason with the journal closed: work, so no backoff.
    let cancel = CancellationToken::new();
    let mut fake = Fake { listed: vec![entry("a", false)], cancel: cancel.clone(), cancel_after: Some(2), ..Fake::default() };
    fake.results.insert("a".into(), VecDeque::from(vec![Ok(summary("budget", true))]));
    run_loop(&settings(), &mut fake, cancel).await.unwrap();
    let times = fake.times.lock().unwrap();
    assert_eq!(times[1] - times[0], Duration::ZERO);
}

#[tokio::test(start_paused = true)]
async fn a_failed_turn_between_successes_does_not_count_toward_set_aside() {
    let cancel = CancellationToken::new();
    let mut fake = Fake { listed: vec![entry("a", false)], cancel: cancel.clone(), ..Fake::default() };
    fake.results.insert("a".into(), VecDeque::from(vec![
        Ok(summary("permission", true)), Ok(summary("permission", true)), Ok(summary("completed", true)),
        Ok(summary("permission", true)), Ok(summary("permission", true)),
    ]));
    fake.cancel_after = Some(6);
    run_loop(&settings(), &mut fake, cancel).await.unwrap();
    // The success resets the count, so "a" is still served on turn 6.
    assert_eq!(fake.turns.lock().unwrap().len(), 6);
}

#[tokio::test(start_paused = true)]
async fn a_signal_during_catalog_discovery_stops_the_loop_at_once() {
    let cancel = CancellationToken::new();
    let mut fake = Fake { listed: vec![entry("a", false)], hang_listing: true, ..Fake::default() };
    let signal = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(1)).await;
        signal.cancel();
    });
    let started = tokio::time::Instant::now();
    run_loop(&settings(), &mut fake, cancel).await.unwrap();
    assert_eq!(started.elapsed(), Duration::from_secs(1));
    assert!(fake.turns.lock().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn configuration_errors_stop_the_loop() {
    let cancel = CancellationToken::new();
    let mut fake = Fake { listed: vec![entry("a", false)], cancel: cancel.clone(), ..Fake::default() };
    fake.results.insert("a".into(), VecDeque::from(vec![Err(RunnerError::Config)]));
    assert_eq!(run_loop(&settings(), &mut fake, cancel).await, Err(RunnerError::Config));
}

#[tokio::test(start_paused = true)]
async fn a_contract_failure_reported_in_the_summary_stops_the_loop() {
    // `run_once` reports a malformed server response mid-turn as a summary
    // whose reason is "contract", not as `Err(Contract)`.
    let cancel = CancellationToken::new();
    let mut fake = Fake {
        listed: vec![entry("a", false), entry("b", false)],
        cancel: cancel.clone(),
        ..Fake::default()
    };
    fake.results.insert("a".into(), VecDeque::from(vec![Ok(summary("contract", true))]));
    assert_eq!(run_loop(&settings(), &mut fake, cancel).await, Err(RunnerError::Config));
    // The loop stopped at once rather than moving on to "b".
    assert_eq!(*fake.turns.lock().unwrap(), ["a"]);
}
```

- [ ] **Step 2: Run to see them fail**

Run: `tools/agentic/gate.sh narrow --lib investigator::runloop`
Expected: compile error.

- [ ] **Step 3: Implement `src/investigator/runloop.rs`:**

```rust
//! `run-loop`: round-robin `run_once` turns over every catalog, forever.
//!
//! One turn at a time, so at most one model call is in flight. Laps with no
//! work back off; a busy provider or a refused credential ends the lap; a
//! catalog whose journal is unusable, or whose run stays unfinished for
//! `FAILED_TURNS` turns in a row, is set aside until the process restarts.

use std::{
    collections::{HashMap, HashSet},
    future::Future,
    time::Duration,
};

use tokio_util::sync::CancellationToken;

use super::{
    client::DirectoryEntry, config::LoopSettings, error::RunnerError, loop_state::JournalScan,
    types::RunSummary,
};

/// Turn reasons (`reason_code` of `Config` and `Contract`) that stop the
/// loop, whether the turn returned them as `Err` or inside its summary.
const FATAL_REASONS: [&str; 2] = ["config", "contract"];

/// Tracing target of the loop's one line per turn and per lap. The CLI's
/// fixed filter lets it through; its fields are catalog ids and fixed codes.
pub const LOOP_LOG_TARGET: &str = "okf_maintenance::loop";

/// What the loop needs from the outside world.
pub trait Turns {
    /// Every catalog the key reaches, sorted by id.
    fn catalogs(&mut self) -> impl Future<Output = Result<Vec<DirectoryEntry>, RunnerError>>;
    /// Unfinished and damaged per-catalog journals: a full scan, once per lap.
    fn journals(&self) -> Result<JournalScan, RunnerError>;
    /// Whether one catalog's journal is unfinished, after its turn.
    fn unfinished(&self, catalog: &str) -> Result<bool, RunnerError>;
    /// One `run_once` for `catalog`, with its own journal and connection.
    fn turn(&mut self, catalog: &str, cancel: CancellationToken) -> impl Future<Output = Result<RunSummary, RunnerError>>;
    /// The last catalog served.
    fn cursor(&self) -> Result<Option<String>, RunnerError>;
    /// Record the last catalog served.
    fn set_cursor(&mut self, catalog: &str) -> Result<(), RunnerError>;
}

/// Failed turns in a row after which a catalog is set aside.
const FAILED_TURNS: u32 = 3;

// How one turn ended, for the loop's bookkeeping.
#[derive(Debug, PartialEq, Eq)]
enum Verdict {
    // The run closed, or met its invocation limit, during this turn.
    Worked,
    // Nothing to do for this catalog right now.
    Idle,
    // Affects every catalog: end the lap.
    Global,
    // This catalog's run is still unfinished: retry on a later lap, and set
    // the catalog aside after FAILED_TURNS of these in a row.
    Failed,
    // This catalog's journal is unusable: skip it for the rest of the process.
    SetAside,
}

// Judged only by how this turn ended. `run_id` and `invocations` are never
// progress: a recovered run carries both from earlier turns, so a refused
// recovery would otherwise look like work on every lap.
#[cfg_attr(dylint_lib = "hyp_tracing", allow(uninstrumented_fn, reason = "per-element predicate: a pure check called per item"))]
fn verdict(result: &Result<RunSummary, RunnerError>) -> Verdict {
    match result {
        Ok(summary) => match summary.reason.as_str() {
            // Provisional: `run_loop` downgrades it to `Failed` when the
            // catalog's journal is still unfinished after the turn.
            "completed" | "budget" => Verdict::Worked,
            "empty" => Verdict::Idle,
            // Owners turned maintenance off before anything was claimed.
            // With a run already open, the run is stranded: a failure.
            "maintenance_off" if summary.run_id.is_none() => Verdict::Idle,
            "provider_busy" | "transport" => Verdict::Global,
            // permission, lease_lost, unknown_accounting, child, deadline...:
            // the run is left unfinished for a later recovery.
            _ => Verdict::Failed,
        },
        // Lock held by another process for this catalog: try again next lap.
        Err(RunnerError::Busy) => Verdict::Idle,
        Err(RunnerError::Transport | RunnerError::ProviderBusy) => Verdict::Global,
        Err(RunnerError::Journal | RunnerError::Io) => Verdict::SetAside,
        Err(_) => Verdict::Failed,
    }
}

/// Run until `cancel` fires. Returns `Ok` on cancellation.
///
/// # Errors
/// `Config` when a turn ends with reason `config` or `contract` (as `Err` or
/// inside its summary), or the catalog listing fails with `Config` or
/// `Contract`: the configuration or the server contract is wrong, so looping
/// cannot help.
#[tracing::instrument(level = "debug", skip_all)]
pub async fn run_loop(settings: &LoopSettings, turns: &mut impl Turns, cancel: CancellationToken) -> Result<(), RunnerError> {
    let min = Duration::from_secs(settings.idle_min_seconds);
    let max = Duration::from_secs(settings.idle_max_seconds);
    let mut idle_sleep = min;
    let mut set_aside: HashSet<String> = HashSet::new();
    let mut failures: HashMap<String, u32> = HashMap::new();
    while !cancel.is_cancelled() {
        // Discovery makes up to 100 listing calls and touches no journal, so
        // a signal drops it at once rather than waiting out the listing.
        let listing = tokio::select! {
            _ = cancel.cancelled() => return Ok(()),
            listing = lap_order(turns, &set_aside) => listing,
        };
        let (order, mut global) = match listing {
            Ok(order) => (order, false),
            Err(RunnerError::Config | RunnerError::Contract) => return Err(RunnerError::Config),
            Err(error) => {
                tracing::warn!(target: LOOP_LOG_TARGET, reason = super::supervisor::reason_code(error), "catalog listing failed");
                (Vec::new(), true)
            }
        };
        let mut worked = false;
        for catalog in order {
            if cancel.is_cancelled() {
                return Ok(());
            }
            let result = turns.turn(&catalog, cancel.child_token()).await;
            if let Err(RunnerError::Cancelled) = result {
                return Ok(());
            }
            let reason = match &result {
                Ok(summary) => summary.reason.clone(),
                Err(error) => super::supervisor::reason_code(*error).to_owned(),
            };
            tracing::info!(target: LOOP_LOG_TARGET, %catalog, %reason, "turn");
            // Judged by reason, not by `Err`: `run_once` hands most runtime
            // failures back as `Ok(summary)` with `reason` set to the error's
            // code, so a malformed server response mid-turn arrives as
            // `Ok(RunSummary { reason: "contract", .. })`. Either way it is
            // the configuration or the server contract, and looping over the
            // other catalogs cannot help.
            if FATAL_REASONS.contains(&reason.as_str()) {
                return Err(RunnerError::Config);
            }
            turns.set_cursor(&catalog)?;
            let mut verdict = verdict(&result);
            // The reason alone cannot show the run finished: `summary` prefers
            // the journal's first stop cause, so a budget-stopped run whose
            // close failed keeps reporting "budget" on every later recovery.
            // Work counts only when the journal is no longer unfinished; a
            // read that fails counts as unfinished. One journal read, not a
            // scan, so a lap stays linear in the number of catalogs.
            if verdict == Verdict::Worked && turns.unfinished(&catalog).unwrap_or(true) {
                verdict = Verdict::Failed;
            }
            if verdict != Verdict::Failed {
                failures.remove(&catalog);
            }
            match verdict {
                Verdict::Worked => worked = true,
                Verdict::Idle => {}
                Verdict::Failed => {
                    // A failed turn is not work, so the lap still backs off.
                    let count = failures.entry(catalog.clone()).or_insert(0);
                    *count += 1;
                    if *count >= FAILED_TURNS {
                        failures.remove(&catalog);
                        set_aside.insert(catalog);
                    }
                }
                Verdict::SetAside => {
                    set_aside.insert(catalog);
                }
                Verdict::Global => {
                    global = true;
                    break;
                }
            }
        }
        if !set_aside.is_empty() {
            tracing::warn!(target: LOOP_LOG_TARGET, set_aside = set_aside.len(), "catalogs set aside");
        }
        if worked && !global {
            idle_sleep = min;
            continue;
        }
        tracing::info!(target: LOOP_LOG_TARGET, sleep_seconds = idle_sleep.as_secs(), "idle");
        tokio::select! {
            _ = cancel.cancelled() => return Ok(()),
            _ = tokio::time::sleep(idle_sleep) => {}
        }
        idle_sleep = (idle_sleep * 2).min(max);
    }
    Ok(())
}

// Unfinished journals first (listed or not), then the listed catalogs
// starting after the cursor. Set-aside catalogs, and catalogs that this
// listing shows suspended or with their store unavailable, are left out, even
// with an unfinished journal: the server would refuse the recovery, and three
// refusals would set the catalog aside until restart. They are tried again on
// the first lap whose listing shows them active.
#[tracing::instrument(level = "trace", skip_all)]
async fn lap_order(turns: &mut impl Turns, set_aside: &HashSet<String>) -> Result<Vec<String>, RunnerError> {
    let directory = turns.catalogs().await?;
    let skipped: HashSet<String> = directory
        .iter()
        .filter(|entry| entry.suspended || entry.unavailable)
        .map(|entry| entry.name.clone())
        .collect();
    let listed: Vec<String> = directory
        .into_iter()
        .filter(|entry| !entry.suspended && !entry.unavailable)
        .map(|entry| entry.name)
        .collect();
    let cursor = turns.cursor()?;
    // Index of the first catalog sorting after the cursor (wraps to 0).
    let start = cursor.map_or(0, |c| listed.partition_point(|name| name.as_str() <= c.as_str()));
    let rotated = listed[start..].iter().chain(&listed[..start]).cloned();
    let journals = turns.journals()?;
    if journals.damaged > 0 {
        tracing::warn!(target: LOOP_LOG_TARGET, damaged = journals.damaged, "damaged journals left untouched");
    }
    let mut order: Vec<String> = Vec::new();
    for catalog in journals.unresolved.into_iter().chain(rotated) {
        if !set_aside.contains(&catalog) && !skipped.contains(&catalog) && !order.contains(&catalog) {
            order.push(catalog);
        }
    }
    Ok(order)
}

#[cfg(test)]
#[path = "runloop_tests.rs"]
mod tests;
```

In `supervisor.rs`, expose the fixed code mapping: add

```rust
/// The fixed reason code of `error`, as journals and summaries spell it.
#[cfg_attr(dylint_lib = "hyp_tracing", allow(uninstrumented_fn, reason = "trivial accessor or conversion: returns or maps a value, a span would record nothing new"))]
pub fn reason_code(error: RunnerError) -> &'static str {
    kind(error)
}
```

Check the test expectations against this implementation before running: in `goes_round_robin...`, cursor `c` gives start index of `d` in `[a, c, d]` (b suspended), so lap 1 is `d, a, c` and lap 2 the same; every turn is idle, so the loop sleeps 60 s between laps, which paused time skips. In `idle_laps_back_off...`, five idle sleeps would be wrong: lap 5 worked, so no sleep after it; lap 6 cancels during the turn. Total 60+120+240+240 = 660 s.

- [ ] **Step 4: Run**

Run: `tools/agentic/gate.sh narrow --lib investigator::runloop`
Expected: PASS. If a test fails, fix the implementation, not the expected order, unless the spec says otherwise.

- [ ] **Step 5: Commit**

```bash
tools/agentic/gate.sh fmt && tools/agentic/gate.sh lint
git add src/investigator
git commit -m "feat(maintenance): add the round-robin run-loop controller"
```

> **Corrected (issue #1326, 2026-12-14).** `src/investigator/runloop.rs` and `runloop_tests.rs` ship as the code above, rustfmt-formatted; all 17 tests pass unchanged. `supervisor::reason_code` is placed just above the test module in `supervisor.rs`. The `Turns` API that Task 11 implements (`catalogs`, `journals`, `unfinished`, `turn`, `cursor`, `set_cursor`) and `runloop::LOOP_LOG_TARGET` are unchanged, so Tasks 11 and 12 need no edits.

> **Corrected (issue #1326, 2026-12-14, review round 1).** The plan's `run_loop` reset the idle delay only when a lap worked and did not end globally, so a lap that completed one catalog and then hit `provider_busy` or `transport` slept at the old, possibly capped delay. The design says any lap with work resets it. The code now sets `idle_sleep = min` whenever `worked`, then continues at once only if the lap did not end globally; the Step 3 snippet above is the superseded form (read `src/investigator/runloop.rs`). The reset test now runs one more lap to observe the next sleep (720 s total), and `work_then_a_busy_provider_in_one_lap_resets_the_backoff` is new, so there are 18 tests. Tasks 11 and 12 are unaffected.

> **Corrected (issue #1326, 2026-12-14, review round 2).** The plan's `lap_order` deduplicated with `order.contains(&catalog)`, which is quadratic when the directory lists thousands of catalogs. The code keeps a `HashSet` beside the `Vec` and pushes only when `seen.insert(..)` succeeds (read `src/investigator/runloop.rs`). The `Fake` in the tests gained a `listings` queue of scripted catalog-listing results, and four tests were added (Config/Contract listing failures stop the loop, transient listing failures back off and retry without turns, a transport result from a turn ends the lap in both forms, and a 2,000-catalog dedupe/order test), so there are 22 tests. Tasks 11 and 12 are unaffected.

---

### Task 11: The `run-loop` command

**Files:**
- Modify: `src/bin/okf-maintenance.rs`
- Test: `src/bin/okf-maintenance/tests.rs`

- [ ] **Step 1: Write failing tests** in `src/bin/okf-maintenance/tests.rs`, next to the existing `dispatch_with` tests:

```rust
fn loop_root() -> tempfile::TempDir {
    tempfile::Builder::new()
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir_in("/var/tmp")
        .unwrap()
}

fn loop_fake(root: &std::path::Path) -> (Fake, Arc<Seen>) {
    let seen = Arc::new(Seen::default());
    let fake = Fake { seen: seen.clone(), mode: "loop".into(), root: root.to_owned() };
    (fake, seen)
}

const LOOP_FLATRATE: &str = r#"
endpoint = "https://example.invalid/mcp"
model = "fake"
allow_model_upload = true
[provider]
kind = "openai_compatible_flatrate"
base_url = "https://gateway.example.invalid/v1"
"#;

#[tokio::test]
async fn run_loop_refuses_a_metered_provider() {
    // Arrange: the legacy (claude_cli) form, without `catalog`.
    let root = loop_root();
    let path = root.path().join("config.toml");
    std::fs::write(&path, format!(
        "endpoint = \"https://example.invalid/mcp\"\nmodel = \"fake\"\nstate_dir = {:?}\n\
         claude_binary = \"/usr/bin/claude\"\nexpected_claude_version = \"fixture\"\n\
         allow_model_upload = true\nacknowledge_inflight_budget_overshoot = true\n",
        root.path().join("state"),
    )).unwrap();
    let (mut fake, seen) = loop_fake(root.path());
    // Act
    let result = run_loop_command(&path, &mut fake).await;
    // Assert
    assert_eq!(result, Err(RunnerError::Config));
    assert_eq!(seen.connect.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn run_loop_refuses_an_unfinished_legacy_journal() {
    // Arrange: a flat-rate config whose state_dir holds a non-terminal
    // run-once journal.
    let root = loop_root();
    let state = root.path().join("state");
    std::fs::create_dir(&state).unwrap();
    std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o700)).unwrap();
    let mut journal = Journal::new(Binding {
        origin: "https://example.invalid".into(),
        endpoint: "https://example.invalid/mcp".into(),
        catalog: "legacy".into(),
        credential_sha256: "a".repeat(64),
    });
    journal.run_id = Some("run-1".into());
    std::fs::write(state.join("journal.json"), serde_json::to_string(&journal).unwrap()).unwrap();
    std::fs::set_permissions(state.join("journal.json"), std::fs::Permissions::from_mode(0o600)).unwrap();
    let path = root.path().join("config.toml");
    std::fs::write(&path, format!("state_dir = {state:?}\n{LOOP_FLATRATE}")).unwrap();
    // SAFETY of the test: synthetic values, set before any thread reads them.
    std::env::set_var("OKF_MAINTENANCE_TOKEN", "TOKEN_CANARY");
    std::env::set_var("OKF_MAINTENANCE_PROVIDER_KEY", "PROVIDER_CANARY");
    let (mut fake, seen) = loop_fake(root.path());
    // Act
    let result = run_loop_command(&path, &mut fake).await;
    // Assert: refused before any connection or adapter.
    assert_eq!(result, Err(RunnerError::Journal));
    assert_eq!(seen.connect.load(Ordering::SeqCst), 0);
    assert_eq!(seen.model.load(Ordering::SeqCst), 0);
}
```

Import `Journal` and `Binding` (`okf_mcp::investigator::{journal::Journal, types::Binding}`) if the test module does not have them yet. If the crate forbids `std::env::set_var` in tests (edition 2024 makes it `unsafe`), run this test through the file's existing subprocess scenario mechanism (`scenario("loop-legacy")` with the variables set on the child) instead, as the other CLI tests do. Give `Fake` a `connect_directory` (Step 3) that increments `seen.connect` and returns a `FakeDirectory` whose `list_catalogs` returns `Ok(vec![])`.

- [ ] **Step 2: Run to see them fail**

Run: `tools/agentic/gate.sh narrow --bin okf-maintenance run_loop`
Expected: FAIL: no `run-loop` subcommand (clap parse error maps to `Config` for the first test, so check the second fails).

- [ ] **Step 3: Implement.** Add the subcommand:

```rust
    /// Investigate every reachable catalog, round-robin, until SIGTERM.
    /// Needs a flat-rate provider and upload consent.
    RunLoop {
        #[arg(long)]
        config: PathBuf,
    },
```

In `dispatch_with`, handle it before the existing `(path, preflight)` match:

```rust
    if let Command::RunLoop { config } = cli.command {
        return run_loop_command(&config, backend).await;
    }
```

Add `connect_directory(endpoint: &str, secrets: &Secrets)` to the `Backend` trait (production: `client::connect_directory(endpoint, secrets)`), with the type `type Directory: DirectoryClient;` where `DirectoryClient` is a small trait in the bin with `async fn list_catalogs(&mut self) -> Result<Vec<DirectoryEntry>, RunnerError>` implemented for `McpClient` by delegating to its inherent method. Then:

```rust
#[tracing::instrument(level = "trace", skip_all)]
async fn run_loop_command(path: &std::path::Path, backend: &mut impl Backend) -> Result<i32, RunnerError> {
    let config = LoopConfig::load(path)?;
    let secrets = Secrets::from_env(config.provider())?;
    let state = LoopState::open(config.state_dir())?;
    let signals = Signals::new()?;
    let cancel = CancellationToken::new();
    // One adapter for the whole process: the turn configs differ only in catalog.
    let probe = config.for_catalog("adapter", config.state_dir())?;
    probe.validate_consent()?;
    let model = Arc::new(backend.model(&probe, &secrets)?);
    let mut turns = ProductionTurns { config: &config, secrets: &secrets, state: &state, backend, model };
    let settings = config.settings();
    until_signal(runloop::run_loop(&settings, &mut turns, cancel.clone()), &cancel, signals).await?;
    Ok(0)
}

struct ProductionTurns<'a, B: Backend> {
    config: &'a LoopConfig,
    secrets: &'a Secrets,
    state: &'a LoopState,
    backend: &'a mut B,
    model: Arc<B::Model>,
}

impl<B: Backend> Turns for ProductionTurns<'_, B> {
    #[tracing::instrument(level = "trace", skip_all)]
    async fn catalogs(&mut self) -> Result<Vec<DirectoryEntry>, RunnerError> {
        let mut directory = self.backend.connect_directory(self.config.endpoint(), self.secrets).await?;
        directory.list_catalogs().await
    }
    #[cfg_attr(dylint_lib = "hyp_tracing", allow(uninstrumented_fn, reason = "one-line adapter that only delegates to an instrumented function"))]
    fn journals(&self) -> Result<JournalScan, RunnerError> { self.state.scan() }
    #[cfg_attr(dylint_lib = "hyp_tracing", allow(uninstrumented_fn, reason = "one-line adapter that only delegates to an instrumented function"))]
    fn unfinished(&self, catalog: &str) -> Result<bool, RunnerError> { self.state.unfinished(catalog) }
    #[tracing::instrument(level = "trace", skip_all)]
    async fn turn(&mut self, catalog: &str, cancel: CancellationToken) -> Result<RunSummary, RunnerError> {
        let journal_dir = self.state.catalog_dir(catalog)?;
        let config = self.config.for_catalog(catalog, &journal_dir)?;
        let store = JournalStore::open(&config.state_dir, &config.binding(self.secrets.token())?)?;
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(config.max_run_seconds);
        // A fresh connection per turn: a refused catalog poisons its client.
        let mut client = network_until(self.backend.connect(&config, self.secrets), &cancel, deadline).await?;
        supervisor::run_once_with_deadline(&config, &mut client, self.model.clone(), &store, &SystemClock, cancel, deadline).await
    }
    #[cfg_attr(dylint_lib = "hyp_tracing", allow(uninstrumented_fn, reason = "one-line adapter that only delegates to an instrumented function"))]
    fn cursor(&self) -> Result<Option<String>, RunnerError> { self.state.cursor() }
    #[cfg_attr(dylint_lib = "hyp_tracing", allow(uninstrumented_fn, reason = "one-line adapter that only delegates to an instrumented function"))]
    fn set_cursor(&mut self, catalog: &str) -> Result<(), RunnerError> { self.state.set_cursor(catalog) }
}
```

A turn whose `connect` fails with `Permission` (catalog refused at connect time) is `SetAside` by the controller's `verdict`; a refused credential shows up first at `catalogs()` and backs off the lap. `LoopConfig::load` already refuses a metered provider.

- [ ] **Step 4: Let the loop's log line through.** In `quiet_logging`, add the loop target to the same fixed filter:

```rust
        .with_filter(
            Targets::new()
                .with_target(supervisor::REJECTION_LOG_TARGET, Level::WARN)
                .with_target(runloop::LOOP_LOG_TARGET, Level::INFO),
        );
```

Update the comment above it: two targets pass, the rejection line and the loop's turn/lap lines, whose fields are catalog ids, counts and fixed reason codes.

- [ ] **Step 5: Run**

Run: `tools/agentic/gate.sh narrow --bin okf-maintenance`
Expected: PASS.

- [ ] **Step 6: Full gate and commit**

```bash
tools/agentic/gate.sh fmt && tools/agentic/gate.sh lint && tools/agentic/gate.sh test
git add src/bin src/investigator
git commit -m "feat(maintenance): add the run-loop command"
```

> **Corrected (issue #1327, 2026-12-14).** Task 11 shipped with these differences from the steps above. `run_loop_command`, `ProductionTurns`, the `DirectoryClient` trait, the `Backend::connect_directory(endpoint, secrets)` method and the two filter targets are as written, except that `dispatch_with` handles `RunLoop` as an arm of its existing `match` (`=> return run_loop_command(...)`) rather than a separate `if let`, and `run_loop_command` listens for signals (`Signals::new()`) right after opening the state, before the adapter exists. The two Step 1 tests run in-process as written (edition 2021, so `set_var` is safe); `loop_fake` takes a mode. The `Fake` backend gained `type Directory = FakeDirectory`, a `Seen.directories` counter, and `FakeClient.state` now comes from the turn config's `state_dir` (the loop's per-catalog journal directory); `FakeModel`'s secrets-address assertion applies only when a connection came first, because the loop builds its adapter before any connection. The scenario child gets `OKF_MAINTENANCE_PROVIDER_KEY` as well. A third test, `run_loop_stops_on_a_signal_logs_only_its_target_and_reuses_one_adapter`, runs the loop in a child process (`loop-signal` scenario, one-second idle waits, bounded polling for the second turn's connection), sends SIGTERM and checks exit 0, one adapter, a fresh connection per turn, and that every stderr line carries the loop's target, which proves the fixed filter passes it and still blocks the fake's rmcp and reqwest events. Task 12 uses none of these symbols; no edits needed there. Run the narrowed gate as `tools/agentic/gate.sh narrow --bin okf-maintenance`.

---

### Task 12: Documentation, example config and changelog

**Files:**
- Create: `examples/maintenance/config-flatrate.toml`
- Modify: `docs/maintenance-kubernetes.md`, `docs/operations.md` (its maintenance section), `README.md` only where it lists runner commands
- Create: `changelog/<UTC timestamp>-maintenance-provider-loop.md` (name from `date -u +%Y-%m-%dT%H-%M-%SZ`, matching the existing files)
- Test: `tests/investigator_cli.rs` (load the new example)

- [ ] **Step 1: Write the failing test** in `tests/investigator_cli.rs`:

```rust
#[test]
fn flatrate_example_config_loads_as_a_loop_config() {
    let config = okf_mcp::investigator::config::LoopConfig::load(std::path::Path::new(
        "examples/maintenance/config-flatrate.toml",
    ))
    .unwrap();
    assert!(config.provider().key_variable() == "OKF_MAINTENANCE_PROVIDER_KEY");
}
```

- [ ] **Step 2: Run to see it fail**

Run: `tools/agentic/gate.sh narrow --test it investigator_cli::flatrate_example`
Expected: FAIL, file not found (`Io`).

- [ ] **Step 3: Write the example:**

```toml
# run-loop with a flat-rate OpenAI-compatible provider. Disabled until the
# operator sets allow_model_upload = true. Catalog text is sent to the
# provider for every catalog whose owners have not turned maintenance off.
endpoint = "https://catalog.example.invalid/mcp"
model = "replace-with-exact-provider-model-id"
state_dir = "/var/lib/okf-maintenance"
allow_model_upload = false
batch_size = 10
max_run_seconds = 1740

[provider]
kind = "openai_compatible_flatrate"
base_url = "https://gateway.example.invalid/v1"
max_output_tokens = 16000
request_timeout_seconds = 300

[loop]
idle_min_seconds = 60
idle_max_seconds = 3600
```

`LoopConfig::load` validates but does not require consent, so the test passes with `allow_model_upload = false`.

- [ ] **Step 4: Docs.** In `docs/maintenance-kubernetes.md` and the operations doc's maintenance section, add (in the docs' existing plain style):
  - Provider kinds: `claude_cli` (metered; unchanged keys, now also accepted in a `[provider]` table) and `openai_compatible_flatrate` (keys, defaults, HTTPS only, strict `json_schema` required of the provider, reasoning tokens count against `max_output_tokens`).
  - Secrets by kind: `ANTHROPIC_API_KEY` or `OKF_MAINTENANCE_PROVIDER_KEY`, plus `OKF_MAINTENANCE_TOKEN`; the token for `run-loop` is Read + `maintenance_report` + all catalogs.
  - `run-loop`: what a lap does, idle backoff, the cursor, set-aside catalogs, the fixed log lines, and that it refuses metered providers.
  - State layout (`lock`, `cursor`, `catalogs/<sha256>/`), the legacy-journal refusal, and key rotation (finish unfinished journals with the old key first).
  - Deployment: a one-replica Deployment with `strategy: Recreate` instead of the CronJob, arguments `run-loop --config ...`, restarts allowed for flat rate and why, `terminationGracePeriodSeconds` at least `request_timeout_seconds` + 60, no probes.
  - Privacy: catalogs are in maintenance unless their owners turn it off; the runner reads them without an unlock; their text goes to the configured provider under the operator's terms.
  - Live check before deploying: one `run-once` for one catalog with `batch_size = 1`, then review the report and the journal.

- [ ] **Step 5: Changelog entry** summarizing the change, the new config keys, the new command and the docs touched (follow the shape of the latest file in `changelog/`).

- [ ] **Step 6: Run and commit**

```bash
tools/agentic/gate.sh narrow --test it investigator_cli::
tools/agentic/gate.sh fmt && tools/agentic/gate.sh lint
git add examples docs changelog tests/investigator_cli.rs README.md
git commit -m "docs(maintenance): document provider kinds and run-loop"
```

---

> **Corrected (issue #1328, 2026-12-14).** Task 12 shipped with these differences. The example sets `state_dir = "/var/lib/okf-maintenance/loop"` (a directory of the loop's own; `run-once` keeps `lock` and `journal.json` in its `state_dir`, so the two must not share one) and comments each key. The test builds a `LoopConfig` and checks the provider kind, key variable, `[loop]` values and endpoint, and that `for_catalog` yields a config whose `validate_consent` is `Config` (no consent). The narrowed gate is `tools/agentic/gate.sh narrow --test it flatrate_example_config_loads_as_a_loop_config`. The docs are in `docs/operations.md` ("Provider kinds and secrets", "The run-loop command", "Privacy and a live check before deploying run-loop"), a Deployment section in `docs/maintenance-kubernetes.md` and the `README.md` runner list. The milestone changelog is `changelog/<UTC ts>-m22-task-12-milestone-docs.md` (compact `%Y%m%dT%H%M%SZ` stamp, like the other M22 entries, not the `%Y-%m-%dT%H-%M-%SZ` form above). The token for `run-loop` is created with `key create ... --access read --all --maintenance-report`.

---

## Spec coverage check

| Spec item | Task |
|---|---|
| Provider kinds, `[provider]` table, legacy flat form, refusals | 2 |
| Secrets: one variable per kind | 2 |
| Billing policy; `budget_usd` optional; consent per kind | 2, 4 |
| OpenAI-compatible adapter: request, caps, redirects, finish reason, usage, retries, lock, no logging | 6 |
| Preflight makes no provider call | 2 (Step 5) |
| Reason codes | 1, 5 |
| `run-loop` refuses metered kinds | 3, 11 |
| Lap: `list_catalogs`, sort, cursor, one `run_once` per catalog, skips | 8, 9, 10, 11 |
| Idle backoff | 10 |
| One call at a time | 6 (`INFERENCE_LOCK`), 10 (sequential turns) |
| Failure scopes (item, catalog, global, journal) | 5, 10 |
| Shutdown on signal | 11 (`until_signal`), 10 |
| Journal layout, loop lock, legacy refusal, unresolved first, orphans | 9, 10 |
| Deployment, privacy note, live check, example, changelog | 12 |

> **Corrected (issue #1659, 2026-12-14).** Three points of the design were not met by Tasks 10 and 11, and the code now meets them (read `src/bin/okf-maintenance.rs` and `src/investigator/runloop.rs`). (1) `run_loop_command` runs `startup_check` after the adapter is built and before the first lap, inside the same `until_signal` as `run_loop` (a signal during discovery drops it, exits 0 and starts no turn): one `connect_directory` plus `list_catalogs`, so a refused credential or unreachable server fails at startup (log line `startup check failed` with a fixed `reason`, exit 4 for `permission` and `transport`, 2 for `config`/`contract`). Turns still connect afresh. (2) A legacy `run-once` journal refusal logs `reason="legacy_journal"` and says to finish it with `okf-maintenance run-once`; the exit code stays 4 (`runner journal failed`). (3) `run_loop` logs one `lap` line per lap under `okf_maintenance::loop` with `catalogs`, `skipped`, `worked`, `failed`, `idle`, `set_aside`, `ended` (`complete`, `global` or `listing` for a finished lap; `cancelled` or `fatal` when a signal or a fatal listing, turn or cursor-write error cuts it short, logged with the counts so far) and `sleep_seconds` (0 when the next lap starts at once or the lap was cut short). A signal in a lap's last turn can come back as an `Ok` summary with reason `cancelled`; `run_loop` checks the cancel token before the lap's normal ending and logs `cancelled` with `sleep_seconds=0`. It replaces the `idle` line and the `catalogs set aside` warning; the `damaged journals left untouched` warning and the per-turn line are unchanged. `lap_order` now returns `(order, skipped)`; the `Turns` trait is unchanged, so Tasks 12 and later need no edits except the docs task (#1328), which should describe these lines.
