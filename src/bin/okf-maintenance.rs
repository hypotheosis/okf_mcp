//! Report-only operator CLI. Dependency tracing is deliberately disabled; only
//! the proposal-rejection line reaches stderr.

use std::{future::Future, io::Write, path::PathBuf, process::ExitCode, sync::Arc};

use clap::{error::ErrorKind, Parser, Subcommand};
use okf_mcp::{
    clock::SystemClock,
    investigator::{
        adapter::ProviderAdapter,
        claude::{self, Inference},
        client::{self, CatalogClient, DirectoryEntry, McpClient},
        config::{LoopConfig, RunnerConfig, Secrets},
        contract,
        error::RunnerError,
        evaluate,
        journal::JournalStore,
        loop_state::{JournalScan, LoopState},
        openai,
        runloop::{self, Turns},
        supervisor,
        types::RunSummary,
    },
};
use tokio_util::sync::CancellationToken;
use tracing::Level;
use tracing_subscriber::{filter::Targets, layer::SubscriberExt, Layer};

#[derive(Parser)]
#[command(
    name = "okf-maintenance",
    version,
    about = "Report-only OKF maintenance runner"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Read-only config, credential presence, provider readiness and MCP schema checks.
    Preflight {
        #[arg(long)]
        config: PathBuf,
    },
    /// Investigate or recover one bounded batch; requires both configured consents.
    RunOnce {
        #[arg(long)]
        config: PathBuf,
    },
    /// Investigate every reachable catalog, round-robin, until SIGINT or SIGTERM.
    /// Needs a flat-rate provider and upload consent.
    RunLoop {
        #[arg(long)]
        config: PathBuf,
    },
    /// Evaluate a version-1 JSON corpus offline, without credentials or inference.
    Evaluate {
        #[arg(long)]
        cases: PathBuf,
    },
}

/// The directory connection `run-loop` lists catalogs through.
trait DirectoryClient {
    async fn list_catalogs(&mut self) -> Result<Vec<DirectoryEntry>, RunnerError>;
}
impl DirectoryClient for McpClient {
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(
            uninstrumented_fn,
            reason = "one-line adapter that only delegates to an instrumented function"
        )
    )]
    async fn list_catalogs(&mut self) -> Result<Vec<DirectoryEntry>, RunnerError> {
        // The inherent method wins over this trait method in a path call.
        McpClient::list_catalogs(self).await
    }
}

// Private injection boundary: tests replace network/inference, not the controller,
// configuration, readiness subprocess, journal, cancellation or output mapping.
trait Backend {
    type Client: CatalogClient;
    type Model: Inference + 'static;
    type Directory: DirectoryClient;
    async fn connect(
        &mut self,
        config: &RunnerConfig,
        secrets: &Secrets,
    ) -> Result<Self::Client, RunnerError>;
    async fn connect_directory(
        &mut self,
        endpoint: &str,
        secrets: &Secrets,
    ) -> Result<Self::Directory, RunnerError>;
    fn model(
        &mut self,
        config: &RunnerConfig,
        secrets: &Secrets,
    ) -> Result<Self::Model, RunnerError>;
}

struct Production;
impl Backend for Production {
    type Client = McpClient;
    type Model = ProviderAdapter;
    type Directory = McpClient;
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(
            uninstrumented_fn,
            reason = "one-line adapter that only delegates to an instrumented function"
        )
    )]
    async fn connect(
        &mut self,
        config: &RunnerConfig,
        secrets: &Secrets,
    ) -> Result<McpClient, RunnerError> {
        client::connect(config, secrets).await
    }
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(
            uninstrumented_fn,
            reason = "one-line adapter that only delegates to an instrumented function"
        )
    )]
    async fn connect_directory(
        &mut self,
        endpoint: &str,
        secrets: &Secrets,
    ) -> Result<McpClient, RunnerError> {
        client::connect_directory(endpoint, secrets).await
    }
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(
            uninstrumented_fn,
            reason = "one-line adapter that only delegates to an instrumented function"
        )
    )]
    fn model(
        &mut self,
        config: &RunnerConfig,
        secrets: &Secrets,
    ) -> Result<ProviderAdapter, RunnerError> {
        ProviderAdapter::new(config, secrets)
    }
}

#[tracing::instrument(level = "trace", skip_all)]
fn write_json(value: &impl serde::Serialize, output: &mut impl Write) -> Result<(), RunnerError> {
    let mut bytes = serde_json::to_vec(value).map_err(|_| RunnerError::Contract)?;
    bytes.push(b'\n');
    output.write_all(&bytes).map_err(|_| RunnerError::Io)
}

#[cfg_attr(
    dylint_lib = "hyp_tracing",
    allow(
        uninstrumented_fn,
        reason = "one-line adapter that only delegates to an instrumented function"
    )
)]
async fn dispatch(cli: Cli) -> Result<i32, RunnerError> {
    dispatch_with(cli, &mut Production, &mut std::io::stdout()).await
}

#[tracing::instrument(level = "trace", skip_all)]
async fn dispatch_with(
    cli: Cli,
    backend: &mut impl Backend,
    output: &mut impl Write,
) -> Result<i32, RunnerError> {
    let (path, preflight) = match cli.command {
        Command::Evaluate { cases } => {
            write_json(&evaluate::run(&cases)?, output)?;
            return Ok(0);
        }
        Command::Preflight { config } => (config, true),
        Command::RunOnce { config } => (config, false),
        Command::RunLoop { config } => return run_loop_command(&config, backend).await,
    };
    let started = tokio::time::Instant::now();
    let config = RunnerConfig::load(&path).map_err(|_| RunnerError::Config)?;
    config.validate_consent()?;
    let secrets = Secrets::from_env(&config.provider)?;
    let deadline = started + std::time::Duration::from_secs(config.max_run_seconds);
    let cancel = CancellationToken::new();
    // Both modes must listen before starting any version/help subprocess.
    let signals = Signals::new()?;
    if preflight {
        let readiness = async {
            let probe = claude::preflight_cli_with_cancel(&config, cancel.clone());
            tokio::pin!(probe);
            tokio::select! {
                biased;
                _ = tokio::time::sleep_until(deadline) => {
                    cancel.cancel();
                    let _ = probe.await;
                    return Err(RunnerError::Budget);
                }
                result = &mut probe => result?,
            }
            let mut client =
                network_until(backend.connect(&config, &secrets), &cancel, deadline).await?;
            contract::validate_tools(
                &network_until(client.list_tools(), &cancel, deadline).await?,
            )?;
            if cancel.is_cancelled() {
                return Err(RunnerError::Cancelled);
            }
            Ok(())
        };
        until_signal(readiness, &cancel, signals).await?;
        write_json(
            &RunSummary {
                run_id: None,
                reported: 0,
                inconclusive: 0,
                failed: 0,
                skipped: 0,
                invocations: 0,
                accounting_known: true,
                reason: "preflight_passed".into(),
            },
            output,
        )?;
        // Readiness is not a completed run, paid-envelope check or grant check.
        return Ok(0);
    }
    let store = JournalStore::open(&config.state_dir, &config.binding(secrets.token())?)?;
    let run = async {
        let mut client =
            network_until(backend.connect(&config, &secrets), &cancel, deadline).await?;
        let model = Arc::new(backend.model(&config, &secrets)?);
        supervisor::run_once_with_deadline(
            &config,
            &mut client,
            model,
            &store,
            &SystemClock,
            cancel.clone(),
            deadline,
        )
        .await
    };
    let summary = until_signal(run, &cancel, signals).await?;
    let status = summary.exit_code();
    write_json(&summary, output)?;
    Ok(i32::from(status))
}

/// `run-loop`: investigate every catalog the key reaches until a signal.
///
/// # Arguments
/// * `path` - the loop configuration file.
/// * `backend` - the network and inference factory (a fake in tests).
///
/// # Returns
/// `Ok(0)` after a signal stopped the loop at a turn boundary.
///
/// # Errors
/// `Config` for a bad or metered configuration, a missing credential, or a
/// listing or turn the loop cannot recover from; `Journal` for an unfinished
/// `run-once` journal in the state directory; `Busy` when another process
/// holds the state lock. All of these are raised before any connection or
/// adapter exists, except the fatal ones the loop meets later.
#[tracing::instrument(level = "trace", skip_all)]
async fn run_loop_command(
    path: &std::path::Path,
    backend: &mut impl Backend,
) -> Result<i32, RunnerError> {
    let config = LoopConfig::load(path)?;
    let secrets = Secrets::from_env(config.provider())?;
    let state = LoopState::open(config.state_dir()).inspect_err(|&error| {
        if error == RunnerError::Journal {
            // The reason code is fixed; the message names the condition and
            // the way out, and carries no path, catalog name or secret.
            tracing::error!(
                target: runloop::LOOP_LOG_TARGET,
                reason = "legacy_journal",
                "run-loop refused: the state directory holds an unfinished or unreadable \
                 run-once journal; finish it with `okf-maintenance run-once`, then start run-loop"
            );
        }
    })?;
    // Listen before any work, so a signal never kills a turn mid-call.
    let signals = Signals::new()?;
    let cancel = CancellationToken::new();
    // One adapter for the whole process: turn configs differ only in catalog.
    let probe = config.for_catalog("adapter", config.state_dir())?;
    probe.validate_consent()?;
    let model = Arc::new(backend.model(&probe, &secrets)?);
    let mut turns = ProductionTurns {
        config: &config,
        secrets: &secrets,
        state: &state,
        backend,
        model,
    };
    let settings = config.settings();
    // The startup check runs under the same signal handling as the loop: it
    // touches no journal, so a signal drops it at once, and no turn starts.
    let run = async {
        let checked = tokio::select! {
            _ = cancel.cancelled() => return Ok(()),
            checked = startup_check(&mut turns) => checked,
        };
        checked?;
        runloop::run_loop(&settings, &mut turns, cancel.clone()).await
    };
    until_signal(run, &cancel, signals).await?;
    Ok(0)
}

/// Connect once and list the catalogs, so a refused credential or an
/// unreachable server stops `run-loop` at startup, before the first lap.
/// Turns still open their own connections.
///
/// # Errors
/// The listing's error, after one log line with its fixed reason code.
#[tracing::instrument(level = "trace", skip_all)]
async fn startup_check(turns: &mut impl Turns) -> Result<(), RunnerError> {
    match turns.catalogs().await {
        Ok(catalogs) => {
            tracing::info!(
                target: runloop::LOOP_LOG_TARGET,
                catalogs = catalogs.len(),
                "startup check passed"
            );
            Ok(())
        }
        Err(error) => {
            tracing::error!(
                target: runloop::LOOP_LOG_TARGET,
                reason = supervisor::reason_code(error),
                "startup check failed"
            );
            Err(error)
        }
    }
}

/// The loop's view of the outside world: the real directory, per-turn
/// connections and journals.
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
        let mut directory = self
            .backend
            .connect_directory(self.config.endpoint(), self.secrets)
            .await?;
        directory.list_catalogs().await
    }
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(
            uninstrumented_fn,
            reason = "one-line adapter that only delegates to an instrumented function"
        )
    )]
    fn journals(&self) -> Result<JournalScan, RunnerError> {
        self.state.scan()
    }
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(
            uninstrumented_fn,
            reason = "one-line adapter that only delegates to an instrumented function"
        )
    )]
    fn unfinished(&self, catalog: &str) -> Result<bool, RunnerError> {
        self.state.unfinished(catalog)
    }
    #[tracing::instrument(level = "trace", skip_all)]
    async fn turn(
        &mut self,
        catalog: &str,
        cancel: CancellationToken,
    ) -> Result<RunSummary, RunnerError> {
        let journal_dir = self.state.catalog_dir(catalog)?;
        let config = self.config.for_catalog(catalog, &journal_dir)?;
        let store = JournalStore::open(&config.state_dir, &config.binding(self.secrets.token())?)?;
        let deadline =
            tokio::time::Instant::now() + std::time::Duration::from_secs(config.max_run_seconds);
        // A fresh connection per turn: a refused catalog poisons its client.
        let mut client = network_until(
            self.backend.connect(&config, self.secrets),
            &cancel,
            deadline,
        )
        .await?;
        supervisor::run_once_with_deadline(
            &config,
            &mut client,
            self.model.clone(),
            &store,
            &SystemClock,
            cancel,
            deadline,
        )
        .await
    }
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(
            uninstrumented_fn,
            reason = "one-line adapter that only delegates to an instrumented function"
        )
    )]
    fn cursor(&self) -> Result<Option<String>, RunnerError> {
        self.state.cursor()
    }
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(
            uninstrumented_fn,
            reason = "one-line adapter that only delegates to an instrumented function"
        )
    )]
    fn set_cursor(&mut self, catalog: &str) -> Result<(), RunnerError> {
        self.state.set_cursor(catalog)
    }
}

// Only network-only setup belongs here: dropping an owned process future would
// bypass its cancellation-and-reap completion boundary.
#[tracing::instrument(level = "trace", skip_all)]
async fn network_until<T>(
    future: impl Future<Output = Result<T, RunnerError>>,
    cancel: &CancellationToken,
    deadline: tokio::time::Instant,
) -> Result<T, RunnerError> {
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(RunnerError::Cancelled),
        _ = tokio::time::sleep_until(deadline) => Err(RunnerError::Budget),
        result = future => result,
    }
}

struct Signals {
    #[cfg(unix)]
    interrupt: tokio::signal::unix::Signal,
    #[cfg(unix)]
    terminate: tokio::signal::unix::Signal,
}
impl Signals {
    #[tracing::instrument(level = "trace", skip_all)]
    fn new() -> Result<Self, RunnerError> {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{signal, SignalKind};
            Ok(Self {
                interrupt: signal(SignalKind::interrupt()).map_err(|_| RunnerError::Io)?,
                terminate: signal(SignalKind::terminate()).map_err(|_| RunnerError::Io)?,
            })
        }
        #[cfg(not(unix))]
        Ok(Self {})
    }
    #[tracing::instrument(level = "trace", skip_all)]
    async fn receive(&mut self) {
        #[cfg(unix)]
        tokio::select! {
            _ = self.interrupt.recv() => {},
            _ = self.terminate.recv() => {},
        }
        #[cfg(not(unix))]
        let _ = tokio::signal::ctrl_c().await;
    }
}

#[tracing::instrument(level = "trace", skip_all)]
async fn until_signal<T>(
    run: impl Future<Output = T>,
    cancel: &CancellationToken,
    mut signals: Signals,
) -> T {
    tokio::pin!(run);
    tokio::select! {
        result = &mut run => result,
        _ = signals.receive() => {
            cancel.cancel();
            // The supervisor owns inference cleanup and durable close/recovery.
            // Dropping/aborting it here would lose that completion boundary.
            run.await
        }
    }
}

#[cfg_attr(
    dylint_lib = "hyp_tracing",
    allow(
        uninstrumented_fn,
        reason = "runs before the subscriber exists, so a span would be recorded nowhere"
    )
)]
fn quiet_logging() -> Result<(), RunnerError> {
    // rmcp can trace complete protocol messages, including evidence and tokens.
    // Never use EnvFilter/RUST_LOG or offer a dependency-verbose override here.
    // The fixed filter passes exactly three targets: the supervisor's rejection
    // line (work ids, indices and check names), the flat-rate adapter's
    // unfinished-reply line (a fixed finish-reason code and a token count) and
    // the loop's turn, lap and idle lines (catalog ids, counts and fixed reason
    // codes). Spans of other targets are filtered out too, so none of their
    // fields print.
    let logs = tracing_subscriber::fmt::layer()
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .with_filter(log_filter());
    tracing::subscriber::set_global_default(tracing_subscriber::registry().with(logs))
        .map_err(|_| RunnerError::Config)
}

/// The runner's fixed log filter: only the three targets `quiet_logging`
/// describes pass, each at its own level; every other target is dropped.
#[cfg_attr(
    dylint_lib = "hyp_tracing",
    allow(
        uninstrumented_fn,
        reason = "runs before the subscriber exists, so a span would be recorded nowhere"
    )
)]
fn log_filter() -> Targets {
    Targets::new()
        .with_target(supervisor::REJECTION_LOG_TARGET, Level::WARN)
        .with_target(openai::PROVIDER_LOG_TARGET, Level::WARN)
        .with_target(runloop::LOOP_LOG_TARGET, Level::INFO)
}

#[cfg_attr(
    dylint_lib = "hyp_tracing",
    allow(
        uninstrumented_fn,
        reason = "runs before the subscriber exists, so a span would be recorded nowhere"
    )
)]
fn entry() -> Result<i32, RunnerError> {
    quiet_logging()?;
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(error)
            if matches!(
                error.kind(),
                ErrorKind::DisplayHelp | ErrorKind::DisplayVersion
            ) =>
        {
            error.print().map_err(|_| RunnerError::Io)?;
            return Ok(0);
        }
        Err(_) => return Err(RunnerError::Config),
    };
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|_| RunnerError::Io)?
        .block_on(dispatch(cli))
}

#[cfg_attr(
    dylint_lib = "hyp_tracing",
    allow(
        uninstrumented_fn,
        reason = "runs before the subscriber exists, so a span would be recorded nowhere"
    )
)]
fn main() -> ExitCode {
    match entry() {
        Ok(status) => ExitCode::from(status as u8),
        Err(error) => {
            eprintln!("{error}");
            ExitCode::from(error.exit_code())
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
#[path = "okf-maintenance/tests.rs"]
mod tests;
