use super::*;
use okf_mcp::{
    investigator::{
        journal::{Journal, PendingMutation},
        types::{
            AllowedTool, Binding, ModelRequest, ModelResult, ModelUsage, Proposal,
            ProposedEvidence, ProposedFinding, ToolRequest,
        },
    },
    maintenance::types::{Category, Lane, Lease, Relationship, RevisionPin},
};
use rmcp::model::Tool;
use serde_json::{json, Value};
use std::{
    os::unix::fs::PermissionsExt,
    process::{Command as Process, Stdio},
    sync::{
        atomic::{AtomicU32, Ordering},
        Mutex,
    },
    time::{Duration, Instant},
};

/// The rejection reason the "rejected" scenario's proposal must produce.
const REJECTION: &str = "finding 0 evidence 0: unknown source_id s7";

#[derive(Default)]
struct Seen {
    connect: AtomicU32,
    directories: AtomicU32,
    model: AtomicU32,
    inference: AtomicU32,
    lists: AtomicU32,
    calls: Mutex<Vec<AllowedTool>>,
    secrets_address: Mutex<Option<usize>>,
}
struct Fake {
    seen: Arc<Seen>,
    mode: String,
    root: PathBuf,
}
struct FakeClient {
    seen: Arc<Seen>,
    mode: String,
    state: PathBuf,
}
struct FakeDirectory {
    // The listing never returns (a hung server).
    hang: bool,
}
impl DirectoryClient for FakeDirectory {
    async fn list_catalogs(&mut self) -> Result<Vec<DirectoryEntry>, RunnerError> {
        if self.hang {
            std::future::pending::<()>().await;
        }
        Ok(vec![DirectoryEntry {
            name: "synthetic".into(),
            suspended: false,
            unavailable: false,
        }])
    }
}
struct FakeModel {
    seen: Arc<Seen>,
    mode: String,
    root: PathBuf,
}
impl Backend for Fake {
    type Client = FakeClient;
    type Model = FakeModel;
    type Directory = FakeDirectory;
    async fn connect_directory(
        &mut self,
        endpoint: &str,
        secrets: &Secrets,
    ) -> Result<FakeDirectory, RunnerError> {
        assert_eq!(endpoint, "https://example.invalid/mcp");
        assert_eq!(secrets.token(), "TOKEN_CANARY");
        self.seen.directories.fetch_add(1, Ordering::SeqCst);
        if self.mode == "loop-bad-credential" {
            return Err(RunnerError::Permission);
        }
        if self.mode == "loop-startup-hang" {
            std::fs::write(self.root.join("ready"), "listing").unwrap();
        }
        Ok(FakeDirectory {
            hang: self.mode == "loop-startup-hang",
        })
    }
    async fn connect(
        &mut self,
        config: &RunnerConfig,
        secrets: &Secrets,
    ) -> Result<FakeClient, RunnerError> {
        let connections = self.seen.connect.fetch_add(1, Ordering::SeqCst) + 1;
        if self.mode == "loop-signal" && connections == 2 {
            // The second turn proves each turn opens its own connection.
            std::fs::write(self.root.join("ready"), "second connection").unwrap();
        }
        assert_eq!(secrets.token(), "TOKEN_CANARY");
        *self.seen.secrets_address.lock().unwrap() = Some(secrets as *const Secrets as usize);
        tracing::error!(target: "rmcp", body = "SOURCE_BODY_CANARY", token = secrets.token(), "REMOTE_ERROR_CANARY");
        tracing::trace!(target: "reqwest", "AUTHORIZATION_CANARY");
        if self.mode.starts_with("network-") {
            if self.mode.contains("connect") {
                std::fs::write(self.root.join("ready"), "connect").unwrap();
                tokio::time::sleep(Duration::from_secs(4)).await;
            } else if self.mode.contains("shared") {
                tokio::time::sleep(Duration::from_millis(650)).await;
            }
        }
        Ok(FakeClient {
            seen: self.seen.clone(),
            mode: self.mode.clone(),
            state: config.state_dir.join("journal.json"),
        })
    }
    fn model(&mut self, _: &RunnerConfig, secrets: &Secrets) -> Result<FakeModel, RunnerError> {
        self.seen.model.fetch_add(1, Ordering::SeqCst);
        // `run-loop` builds its one adapter before any connection exists.
        if let Some(address) = *self.seen.secrets_address.lock().unwrap() {
            assert_eq!(address, secrets as *const Secrets as usize);
        }
        assert_eq!(secrets.provider_key(), "PROVIDER_CANARY");
        Ok(FakeModel {
            seen: self.seen.clone(),
            mode: self.mode.clone(),
            root: self.root.clone(),
        })
    }
}
impl FakeClient {
    fn report(&self, state: &str) -> Value {
        let now = chrono::Utc::now();
        json!({"id":"run", "state":state,"actor":"fixture", "created_at":now.to_rfc3339(),
            "deadline":(now + chrono::Duration::seconds(3600)).to_rfc3339(),
            "ended_at":null,"reason":null,"primary_count":if matches!(self.mode.as_str(), "aging" | "signal" | "rejected") {1} else {0},
            "completed_count":0,"failed_count":0,"inconclusive_count":0,"superseded_count":0})
    }
}
impl CatalogClient for FakeClient {
    async fn list_tools(&mut self) -> Result<Vec<Tool>, RunnerError> {
        self.seen.lists.fetch_add(1, Ordering::SeqCst);
        if self.mode.starts_with("network-") && !self.mode.contains("connect") {
            std::fs::write(
                self.state.parent().unwrap().parent().unwrap().join("ready"),
                "discovery",
            )
            .unwrap();
            // Private factory simulates two paginated network reads. Actual SDK
            // pagination cancellation is covered separately in client_tests.
            for _ in 0..2 {
                tokio::time::sleep(Duration::from_millis(if self.mode.contains("shared") {
                    350
                } else {
                    2000
                }))
                .await;
            }
        }
        if self.mode == "schema" {
            return Ok(vec![]);
        }
        Ok(serde_json::from_str(include_str!("../../investigator/contract_tools.json")).unwrap())
    }
    async fn call(&mut self, request: ToolRequest) -> Result<Value, RunnerError> {
        self.seen.calls.lock().unwrap().push(request.tool);
        let j: Journal = serde_json::from_slice(&std::fs::read(&self.state).unwrap()).unwrap();
        assert_eq!(j.binding.credential_sha256.len(), 64);
        assert!(!serde_json::to_string(&j).unwrap().contains("TOKEN_CANARY"));
        if matches!(
            request.tool,
            AllowedTool::Claim | AllowedTool::Submit | AllowedTool::Close
        ) {
            assert_eq!(j.pending.as_ref().unwrap().request.args, request.args);
        }
        if self.mode == "partial" && request.tool == AllowedTool::GetRun {
            return Err(RunnerError::Contract);
        }
        let mut value = match request.tool {
            AllowedTool::Claim => {
                json!({"run_id":"run", "leases":if matches!(self.mode.as_str(), "aging" | "signal" | "rejected") { vec![Lease {
                run_id:"run".into(),work_id:"work".into(),token:"LEASE_CANARY".into(),
                pin:RevisionPin {path:"/fixture.md".into(), revision:1}, reasons:vec![Lane::Aging],
                expires_at:(chrono::Utc::now()+chrono::Duration::seconds(900)).to_rfc3339(),
            }] } else {vec![]}})
            }
            AllowedTool::GetRun => json!({"run":self.report("running"),"work":[]}),
            AllowedTool::ReadRevision => {
                json!({"pin":{"path":"/fixture.md","revision":1},"content":"Synthetic evidence","outdated":false})
            }
            AllowedTool::GetConcept => {
                json!({"catalog":"synthetic","catalog_label":"synthetic","path":"/fixture.md","title":"Fixture","frontmatter":{},"frontmatter_error":null,"lines":1,"chars":18,"truncated":false,"body":"Synthetic evidence","raw":"Synthetic evidence","links":[],"backlinks":[]})
            }
            AllowedTool::Search => json!({"hits":[],"skipped":[]}),
            AllowedTool::Submit => {
                if self.mode == "rejected" {
                    assert_eq!(request.args["submission"]["outcome"], "failed");
                    assert_eq!(
                        request.args["submission"]["summary"],
                        format!("Proposal rejected: {REJECTION}")
                    );
                }
                if self.mode == "aging" {
                    assert_eq!(request.args["submission"]["outcome"], "inconclusive");
                    assert_eq!(request.args["submission"]["assessment"], "unverifiable");
                }
                json!({"run_id":"run","work_id":"work","outcome":request.args["submission"]["outcome"],"finding_ids":[],"outdated":false})
            }
            AllowedTool::Close => self.report(request.args["state"].as_str().unwrap()),
            _ => panic!("unexpected tool"),
        };
        if request.tool != AllowedTool::Search {
            value["catalog"] = json!("synthetic");
        }
        Ok(value)
    }
}
impl Inference for FakeModel {
    async fn infer(
        &self,
        _: ModelRequest,
        cancel: CancellationToken,
    ) -> Result<ModelResult, RunnerError> {
        self.seen.inference.fetch_add(1, Ordering::SeqCst);
        if self.mode == "signal" {
            std::fs::write(self.root.join("ready"), "ready").unwrap();
            cancel.cancelled().await;
            // Completion must be awaited, not merely cancellation requested.
            tokio::time::sleep(Duration::from_millis(80)).await;
            std::fs::write(self.root.join("reaped"), "completed").unwrap();
            return Err(RunnerError::Cancelled);
        }
        let findings = if self.mode == "rejected" {
            vec![ProposedFinding {
                category: Category::UnverifiableClaim,
                assertion: "Fixture claim".into(),
                follow_up: "Ask owner".into(),
                uncertainty: "Unverified".into(),
                relationship: Relationship::DirectStatement,
                evidence: vec![ProposedEvidence {
                    source_id: "s7".into(),
                    excerpt: "EXCERPT_CANARY".into(),
                }],
            }]
        } else {
            vec![]
        };
        Ok(ModelResult {
            proposal: Proposal {
                summary: "Catalog only".into(),
                findings,
            },
            usage: ModelUsage {
                input: 1,
                output: 1,
                cache_creation: 0,
                cache_read: 0,
                cost_microusd: 1,
            },
        })
    }
}

fn child(mode: &str, root: &std::path::Path) -> Process {
    let mut command = Process::new(std::env::current_exe().unwrap());
    command
        .args(["--ignored", "--exact", "tests::cli_scenario", "--nocapture"])
        .env("CLI_TEST_MODE", mode)
        .env("CLI_TEST_ROOT", root)
        .env("OKF_MAINTENANCE_TOKEN", "TOKEN_CANARY")
        .env("ANTHROPIC_API_KEY", "PROVIDER_CANARY")
        .env("OKF_MAINTENANCE_PROVIDER_KEY", "PROVIDER_CANARY")
        .env_remove("DATABASE_URL")
        .env("RUST_LOG", "trace,rmcp=trace,reqwest=trace");
    command
}
fn check_output(output: std::process::Output) {
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.stderr.is_empty());
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(!stdout.contains("CANARY"));
    assert!(stdout.contains("test result: ok"));
}
fn scenario(mode: &str) {
    let root = tempfile::tempdir_in("/var/tmp").unwrap();
    check_output(child(mode, root.path()).output().unwrap());
}
#[test]
fn investigator_cli_preflight_is_nonmutating() {
    scenario("preflight");
    scenario("schema");
}
#[test]
fn investigator_cli_consent_precedes_all_side_effects() {
    for mode in ["no-consent", "upload-only", "budget-only"] {
        scenario(mode);
    }
}
#[test]
fn investigator_cli_lock_contention_exits_3() {
    scenario("lock");
}
#[test]
fn investigator_cli_partial_recovery_exits_4() {
    scenario("partial");
}
#[test]
fn investigator_cli_empty_and_aging_exit_0() {
    scenario("empty");
    scenario("aging");
}
#[test]
fn investigator_cli_quiet_sdk_and_child_stderr() {
    scenario("preflight");
    scenario("childfail");
}
#[test]
fn investigator_cli_logs_only_the_rejection_reason() {
    let root = tempfile::tempdir_in("/var/tmp").unwrap();
    let output = child("rejected", root.path()).output().unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(output.status.success(), "{stdout}\n{stderr}");
    assert!(stdout.contains("test result: ok"));
    // One line, at warn, naming the work item and the reason; no canaries,
    // no excerpt text and nothing from rmcp or reqwest.
    let lines: Vec<_> = stderr.lines().collect();
    assert_eq!(lines.len(), 1, "{stderr}");
    for needle in [
        "WARN",
        "maintenance proposal rejected",
        "work_id=work",
        REJECTION,
    ] {
        assert!(lines[0].contains(needle), "{stderr}");
    }
    assert!(!stderr.contains("CANARY") && !stdout.contains("CANARY"));
}
#[test]
fn investigator_cli_signals_await_cleanup() {
    for signal in ["-INT", "-TERM"] {
        let root = tempfile::tempdir_in("/var/tmp").unwrap();
        let mut process = child("signal", root.path())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(20);
        while !root.path().join("ready").exists() {
            assert!(
                process.try_wait().unwrap().is_none(),
                "helper exited before inference"
            );
            if Instant::now() > deadline {
                process.kill().unwrap();
                let _ = process.wait();
                panic!("helper did not start inference");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(Process::new("kill")
            .args([signal, &process.id().to_string()])
            .status()
            .unwrap()
            .success());
        let deadline = Instant::now() + Duration::from_secs(5);
        while process.try_wait().unwrap().is_none() {
            if Instant::now() >= deadline {
                process.kill().unwrap();
                process.wait().unwrap();
                panic!("helper did not finish signal cleanup");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        check_output(process.wait_with_output().unwrap());
        assert!(root.path().join("reaped").exists());
    }
}

#[test]
fn investigator_cli_network_setup_obeys_deadline_and_signals() {
    for command in ["runonce", "preflight"] {
        for phase in ["connect", "discovery", "shared"] {
            for stop in ["deadline", "INT", "TERM"] {
                let root = tempfile::tempdir_in("/var/tmp").unwrap();
                let mode = format!("network-{command}-{phase}-{stop}");
                let mut process = child(&mode, root.path())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .spawn()
                    .unwrap();
                let started = Instant::now();
                if stop != "deadline" {
                    while !root.path().join("ready").exists() {
                        if started.elapsed() > Duration::from_secs(5)
                            || process.try_wait().unwrap().is_some()
                        {
                            let _ = process.kill();
                            let output = process.wait_with_output().unwrap();
                            panic!("setup not reached: {mode}: {:?}", output);
                        }
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    assert!(Process::new("kill")
                        .args([&format!("-{stop}"), &process.id().to_string()])
                        .status()
                        .unwrap()
                        .success());
                }
                let stopping = Instant::now();
                while process.try_wait().unwrap().is_none() {
                    if stopping.elapsed() > Duration::from_millis(1800) {
                        process.kill().unwrap();
                        process.wait().unwrap();
                        panic!("setup did not stop promptly: {mode}");
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                check_output(process.wait_with_output().unwrap());
            }
        }
    }
}

#[test]
fn investigator_cli_readiness_signals_reap_before_exit() {
    for command in ["preflight", "runonce"] {
        for phase in ["version", "help"] {
            for signal in ["SIGINT", "SIGTERM"] {
                probe_scenario(&format!("probe-{command}-{phase}"), signal);
            }
        }
    }
}

#[test]
fn investigator_cli_readiness_deadline_reaps_before_exit() {
    for phase in ["version", "help"] {
        probe_scenario(&format!("probe-deadline-{phase}"), "deadline");
    }
}

fn probe_scenario(mode: &str, signal: &str) {
    let root = tempfile::tempdir_in("/var/tmp").unwrap();
    let output = Process::new("python3")
        .arg("tests/fixtures/investigator/claude/readiness_signals.py")
        .arg(std::env::current_exe().unwrap())
        .arg(signal)
        .env("CLI_TEST_MODE", mode)
        .env("CLI_TEST_ROOT", root.path())
        .env("OKF_MAINTENANCE_TOKEN", "TOKEN_CANARY")
        .env("ANTHROPIC_API_KEY", "PROVIDER_CANARY")
        .env_remove("DATABASE_URL")
        .env("RUST_LOG", "trace,rmcp=trace")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{mode}/{signal}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

const LOOP_FLATRATE: &str = r#"
endpoint = "https://example.invalid/mcp"
model = "fake"
allow_model_upload = true
[provider]
kind = "openai_compatible_flatrate"
base_url = "https://gateway.example.invalid/v1"
"#;

fn loop_root() -> tempfile::TempDir {
    tempfile::Builder::new()
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir_in("/var/tmp")
        .unwrap()
}

fn loop_fake(root: &std::path::Path, mode: &str) -> (Fake, Arc<Seen>) {
    let seen = Arc::new(Seen::default());
    let fake = Fake {
        seen: seen.clone(),
        mode: mode.into(),
        root: root.to_owned(),
    };
    (fake, seen)
}

#[tokio::test]
async fn run_loop_refuses_a_metered_provider() {
    // Arrange: the legacy (claude_cli) form, without `catalog`.
    let root = loop_root();
    let path = root.path().join("config.toml");
    std::fs::write(
        &path,
        format!(
            "endpoint = \"https://example.invalid/mcp\"\nmodel = \"fake\"\nstate_dir = {:?}\n\
             claude_binary = \"/usr/bin/claude\"\nexpected_claude_version = \"fixture\"\n\
             allow_model_upload = true\nacknowledge_inflight_budget_overshoot = true\n",
            root.path().join("state"),
        ),
    )
    .unwrap();
    let (mut fake, seen) = loop_fake(root.path(), "loop");
    // Act
    let result = run_loop_command(&path, &mut fake).await;
    // Assert
    assert_eq!(result, Err(RunnerError::Config));
    assert_eq!(seen.connect.load(Ordering::SeqCst), 0);
    assert_eq!(seen.directories.load(Ordering::SeqCst), 0);
    assert_eq!(seen.model.load(Ordering::SeqCst), 0);
}

/// A `MakeWriter` that collects everything the loop logs into one buffer.
#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);
impl std::io::Write for Captured {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Captured {
    type Writer = Captured;
    fn make_writer(&'a self) -> Captured {
        self.clone()
    }
}
impl Captured {
    /// Log to this buffer, through the CLI's own fixed filter, until the
    /// returned guard drops.
    fn install(&self) -> tracing::subscriber::DefaultGuard {
        let logs = tracing_subscriber::fmt::layer()
            .with_writer(self.clone())
            .with_ansi(false)
            .with_filter(log_filter());
        tracing::subscriber::set_default(tracing_subscriber::registry().with(logs))
    }
    fn text(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }
}

#[tokio::test]
async fn run_loop_stops_at_startup_when_the_credential_is_refused() {
    // Arrange: a valid flat-rate config and a directory that refuses the key.
    let root = loop_root();
    let path = root.path().join("config.toml");
    std::fs::write(
        &path,
        format!(
            "state_dir = {:?}\n{LOOP_FLATRATE}",
            root.path().join("state")
        ),
    )
    .unwrap();
    std::env::set_var("OKF_MAINTENANCE_TOKEN", "TOKEN_CANARY");
    std::env::set_var("OKF_MAINTENANCE_PROVIDER_KEY", "PROVIDER_CANARY");
    let (mut fake, seen) = loop_fake(root.path(), "loop-bad-credential");
    let logs = Captured::default();
    let _guard = logs.install();
    // Act
    let result = run_loop_command(&path, &mut fake).await;
    // Assert: one startup connection, no turn connection, no inference.
    assert_eq!(result, Err(RunnerError::Permission));
    assert_eq!(seen.directories.load(Ordering::SeqCst), 1);
    assert_eq!(seen.connect.load(Ordering::SeqCst), 0);
    assert_eq!(seen.inference.load(Ordering::SeqCst), 0);
    let text = logs.text();
    assert!(text.contains("startup check failed"), "{text}");
    assert!(text.contains("reason=\"permission\""), "{text}");
    assert!(!text.contains("CANARY") && !text.contains("lap"), "{text}");
}

#[tokio::test]
async fn run_loop_logs_a_startup_line_when_the_check_passes() {
    // Arrange: a directory that answers with no catalogs.
    let logs = Captured::default();
    let _guard = logs.install();
    struct One;
    impl Turns for One {
        async fn catalogs(&mut self) -> Result<Vec<DirectoryEntry>, RunnerError> {
            Ok(Vec::new())
        }
        fn journals(&self) -> Result<JournalScan, RunnerError> {
            Ok(JournalScan::default())
        }
        fn unfinished(&self, _: &str) -> Result<bool, RunnerError> {
            Ok(false)
        }
        async fn turn(&mut self, _: &str, _: CancellationToken) -> Result<RunSummary, RunnerError> {
            Err(RunnerError::Cancelled)
        }
        fn cursor(&self) -> Result<Option<String>, RunnerError> {
            Ok(None)
        }
        fn set_cursor(&mut self, _: &str) -> Result<(), RunnerError> {
            Ok(())
        }
    }
    // Act
    let result = startup_check(&mut One).await;
    // Assert
    assert_eq!(result, Ok(()));
    let text = logs.text();
    assert!(text.contains("startup check passed"), "{text}");
    assert!(text.contains("catalogs=0"), "{text}");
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
    let file = state.join("journal.json");
    std::fs::write(&file, serde_json::to_string(&journal).unwrap()).unwrap();
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
    let path = root.path().join("config.toml");
    std::fs::write(&path, format!("state_dir = {state:?}\n{LOOP_FLATRATE}")).unwrap();
    // Synthetic values. Edition 2021: set_var is safe, and no other test in this
    // binary reads these names in-process (the scenarios set them on children).
    std::env::set_var("OKF_MAINTENANCE_TOKEN", "TOKEN_CANARY");
    std::env::set_var("OKF_MAINTENANCE_PROVIDER_KEY", "PROVIDER_CANARY");
    let (mut fake, seen) = loop_fake(root.path(), "loop");
    let logs = Captured::default();
    let _guard = logs.install();
    // Act
    let result = run_loop_command(&path, &mut fake).await;
    // Assert: refused before any connection or adapter, with the way out.
    assert_eq!(result, Err(RunnerError::Journal));
    let text = logs.text();
    assert!(text.contains("okf-maintenance run-once"), "{text}");
    assert!(text.contains("reason=\"legacy_journal\""), "{text}");
    assert!(
        !text.contains("CANARY") && !text.contains("journal.json"),
        "{text}"
    );
    assert_eq!(seen.connect.load(Ordering::SeqCst), 0);
    assert_eq!(seen.directories.load(Ordering::SeqCst), 0);
    assert_eq!(seen.model.load(Ordering::SeqCst), 0);
}

/// Run the `run-loop` child in `mode`, wait (bounded) until it writes `ready`,
/// send SIGTERM, wait (bounded) for it to stop, and return its output and the
/// time the stop took.
fn loop_child_until_signal(mode: &str) -> (std::process::Output, Duration) {
    let root = tempfile::tempdir_in("/var/tmp").unwrap();
    let mut process = child(mode, root.path())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // Bounded wait for the child's ready marker.
    let deadline = Instant::now() + Duration::from_secs(30);
    while !root.path().join("ready").exists() {
        assert!(
            process.try_wait().unwrap().is_none(),
            "helper exited before it was ready"
        );
        if Instant::now() > deadline {
            process.kill().unwrap();
            let _ = process.wait();
            panic!("helper did not become ready");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let signalled = Instant::now();
    assert!(Process::new("kill")
        .args(["-TERM", &process.id().to_string()])
        .status()
        .unwrap()
        .success());
    let deadline = Instant::now() + Duration::from_secs(10);
    while process.try_wait().unwrap().is_none() {
        if Instant::now() >= deadline {
            process.kill().unwrap();
            process.wait().unwrap();
            panic!("helper did not stop after SIGTERM");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let stopped = signalled.elapsed();
    (process.wait_with_output().unwrap(), stopped)
}

#[test]
fn run_loop_stops_on_a_signal_during_the_startup_check_without_a_turn() {
    // The child's startup listing never returns; it reports ready once the
    // listing has begun. The child itself asserts: exit 0, one directory
    // connection, no turn connection.
    let (output, stopped) = loop_child_until_signal("loop-startup-hang");
    let stdout = String::from_utf8(output.stdout).unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(output.status.success(), "{stdout}\n{stderr}");
    assert!(stdout.contains("test result: ok"), "{stdout}\n{stderr}");
    assert!(stopped < Duration::from_secs(5), "{stopped:?}");
    assert!(
        !stderr.contains("loop: turn ") && !stderr.contains("loop: lap "),
        "{stderr}"
    );
    assert!(!stderr.contains("startup check"), "{stderr}");
}

#[test]
fn run_loop_stops_on_a_signal_logs_only_its_target_and_reuses_one_adapter() {
    let (output, _) = loop_child_until_signal("loop-signal");
    let stdout = String::from_utf8(output.stdout).unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(output.status.success(), "{stdout}\n{stderr}");
    assert!(stdout.contains("test result: ok"), "{stdout}\n{stderr}");
    // The loop's lines pass the fixed filter; the fake's rmcp and reqwest
    // events, which the scenario emits on every connection, do not.
    assert!(stderr.contains("catalog=synthetic"), "{stderr}");
    // Startup check once, then exactly one lap line per lap (the idle lap
    // sleeps for the configured second), and one turn line per turn.
    assert_eq!(
        stderr.matches("startup check passed").count(),
        1,
        "{stderr}"
    );
    assert!(
        stderr.contains("lap") && stderr.contains("sleep_seconds=1"),
        "{stderr}"
    );
    assert!(stderr.contains("ended=\"complete\""), "{stderr}");
    let laps = stderr
        .lines()
        .filter(|line| line.contains("loop: lap "))
        .count();
    let turns = stderr
        .lines()
        .filter(|line| line.contains("loop: turn "))
        .count();
    assert!(laps >= 1 && turns >= laps, "{stderr}");
    for line in stderr.lines() {
        assert!(line.contains("okf_maintenance::loop"), "{line}");
    }
    assert!(!stderr.contains("CANARY") && !stdout.contains("CANARY"));
}

#[test]
#[ignore = "subprocess helper: invoked by CLI boundary tests with isolated synthetic environment"]
fn cli_scenario() {
    // Harness arguments are invalid runner arguments; entry must install the
    // production logging policy before parsing or any SDK use.
    assert_eq!(entry(), Err(RunnerError::Config));
    let mode = std::env::var("CLI_TEST_MODE").unwrap();
    let root = PathBuf::from(std::env::var_os("CLI_TEST_ROOT").unwrap());
    std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
    if mode == "loop-signal" || mode == "loop-startup-hang" {
        loop_signal_scenario(&root, &mode);
        return;
    }
    let binary = root.join("fake-ready");
    let script = if mode == "childfail" {
        "#!/bin/sh\nprintf 'CHILD_STDERR_CANARY' >&2\nexit 7\n"
    } else {
        "#!/bin/sh\nprintf 'CHILD_STDERR_CANARY' >&2\ncase \"$1\" in\n--version) printf 'fixture\\n';;\n--help) printf '%s\\n' '--print --output-format --json-schema --tools --strict-mcp-config --mcp-config --bare --restricted --disable-slash-commands --no-session-persistence --no-chrome --setting-sources --model --max-budget-usd';;\n*) exit 99;;\nesac\n"
    };
    let stalled;
    let script = if mode.starts_with("probe-") {
        let phase = mode.rsplit('-').next().unwrap();
        stalled = format!("#!/usr/bin/python3\nimport os, sys, time\nif sys.argv[1] == '--{phase}':\n    with open({:?}, 'w') as f: f.write(str(os.getpid()))\n    time.sleep(60)\nelif sys.argv[1] == '--version': print('fixture')\nelse: print('--print --output-format --json-schema --tools --strict-mcp-config --mcp-config --bare --restricted --disable-slash-commands --no-session-persistence --no-chrome --setting-sources --model --max-budget-usd')\n", root.join("probe.pid"));
        &stalled
    } else {
        script
    };
    std::fs::write(&binary, script).unwrap();
    std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o700)).unwrap();
    let config: RunnerConfig = serde_json::from_value(json!({
        "endpoint":"https://example.invalid/mcp", "catalog":"synthetic", "claude_binary":binary,
        "expected_claude_version":"fixture", "model":"fake", "state_dir":root.join("state"),
        "max_run_seconds": if mode.starts_with("probe-deadline-") || (mode.starts_with("network-") && mode.contains("deadline")) { 1 } else { 1800 },
        "allow_model_upload": !matches!(mode.as_str(), "no-consent" | "budget-only"),
        "acknowledge_inflight_budget_overshoot": !matches!(mode.as_str(), "no-consent" | "upload-only")
    }))
    .unwrap();
    let path = root.join("config.toml");
    std::fs::write(&path, toml::to_string(&config).unwrap()).unwrap();
    let binding = config.binding("TOKEN_CANARY").unwrap();
    let held = if mode == "lock" {
        Some(JournalStore::open(&config.state_dir, &binding).unwrap())
    } else {
        None
    };
    if mode == "partial" {
        let store = JournalStore::open(&config.state_dir, &binding).unwrap();
        let mut journal = Journal::new(binding.clone());
        journal.pending = Some(
            PendingMutation::new(
                ToolRequest {
                    tool: AllowedTool::Claim,
                    args: json!({"batch_size":10,"idempotency_key":"original-claim-key"}),
                },
                "synthetic",
            )
            .unwrap(),
        );
        store.save(&journal).unwrap();
    }
    let seen = Arc::new(Seen::default());
    let mut backend = Fake {
        seen: seen.clone(),
        mode: mode.clone(),
        root: root.clone(),
    };
    let preflight = matches!(mode.as_str(), "preflight" | "schema" | "childfail")
        || mode.starts_with("probe-preflight-")
        || mode.contains("network-preflight");
    let cli = Cli {
        command: if preflight {
            Command::Preflight { config: path }
        } else {
            Command::RunOnce { config: path }
        },
    };
    let mut output = Vec::new();
    let result = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let result = dispatch_with(cli, &mut backend, &mut output).await;
            if mode.starts_with("probe-") {
                let pid = std::fs::read_to_string(root.join("probe.pid")).unwrap();
                assert!(
                    !std::path::Path::new(&format!("/proc/{pid}")).exists(),
                    "probe not reaped at dispatch return"
                );
            }
            result
        });
    let status = result.unwrap_or_else(|error| i32::from(error.exit_code()));
    match mode.as_str() {
        mode if mode.starts_with("network-") => {
            assert_eq!(
                result,
                Err(if mode.contains("deadline") {
                    RunnerError::Budget
                } else {
                    RunnerError::Cancelled
                })
            );
            assert_eq!(status, 4);
            assert!(output.is_empty());
            assert!(seen.calls.lock().unwrap().is_empty());
            assert_eq!(seen.inference.load(Ordering::SeqCst), 0);
        }
        mode if mode.starts_with("probe-") => {
            assert_eq!(
                result,
                Err(if mode.starts_with("probe-deadline-") {
                    RunnerError::Budget
                } else {
                    RunnerError::Cancelled
                })
            );
            assert_eq!(status, 4);
            assert!(output.is_empty());
            assert_eq!(seen.lists.load(Ordering::SeqCst), 0);
            assert!(seen.calls.lock().unwrap().is_empty());
            assert_eq!(seen.inference.load(Ordering::SeqCst), 0);
        }
        "no-consent" | "upload-only" | "budget-only" => {
            assert_eq!(status, 2);
            assert!(output.is_empty());
            assert!(!config.state_dir.exists());
            assert_eq!(seen.connect.load(Ordering::SeqCst), 0);
            assert_eq!(seen.model.load(Ordering::SeqCst), 0);
        }
        "preflight" => {
            assert_eq!(status, 0);
            assert_eq!(
                serde_json::from_slice::<Value>(&output).unwrap(),
                json!({"run_id":null,"reported":0,"inconclusive":0,"failed":0,"skipped":0,"invocations":0,"accounting_known":true,"reason":"preflight_passed"})
            );
            assert!(!config.state_dir.exists());
            assert_eq!(seen.lists.load(Ordering::SeqCst), 1);
        }
        "schema" | "childfail" => {
            assert_eq!(status, 2);
            assert!(output.is_empty());
            assert!(!config.state_dir.exists());
        }
        "lock" => {
            assert_eq!(status, 3);
            assert!(output.is_empty());
            assert_eq!(seen.connect.load(Ordering::SeqCst), 0);
        }
        _ => {
            let summary: RunSummary = serde_json::from_slice(&output).unwrap();
            assert_eq!(
                status,
                if matches!(mode.as_str(), "partial" | "signal" | "rejected") {
                    4
                } else {
                    0
                }
            );
            assert_eq!(summary.run_id.as_deref(), Some("run"));
            if mode == "aging" {
                assert_eq!(summary.inconclusive, 1);
                assert_eq!(summary.invocations, 1);
            }
            if mode == "rejected" {
                assert_eq!(summary.failed, 1);
                assert_eq!(summary.reason, "completed");
            }
            if mode == "empty" {
                assert_eq!(summary.reason, "empty");
                assert_eq!(summary.invocations, 0);
            }
            if mode == "partial" {
                assert_eq!(summary.reason, "contract");
                assert_eq!(summary.invocations, 0);
            }
            if mode == "signal" {
                assert_eq!(summary.reason, "cancelled");
                assert!(root.join("reaped").exists());
            }
            let store = JournalStore::open(&config.state_dir, &binding).unwrap();
            let j = store.load().unwrap().unwrap();
            assert_eq!(j.binding, binding);
            assert_eq!(j.terminal, mode != "partial");
        }
    }
    if preflight {
        assert_eq!(seen.model.load(Ordering::SeqCst), 0);
        assert_eq!(seen.inference.load(Ordering::SeqCst), 0);
        assert!(seen.calls.lock().unwrap().is_empty());
    }
    assert!(!String::from_utf8(output).unwrap().contains("CANARY"));
    drop(held);
}

/// Child side of the run-loop signal test: runs `run-loop` against the fake
/// backend until the parent's SIGTERM, then checks the loop stopped cleanly.
fn loop_signal_scenario(root: &std::path::Path, mode: &str) {
    let path = root.join("config.toml");
    std::fs::write(
        &path,
        format!(
            "state_dir = {:?}\n{LOOP_FLATRATE}\n[loop]\nidle_min_seconds = 1\nidle_max_seconds = 1\n",
            root.join("state")
        ),
    )
    .unwrap();
    let (mut backend, seen) = loop_fake(root, mode);
    let cli = Cli {
        command: Command::RunLoop { config: path },
    };
    let mut output = Vec::new();
    let result = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(dispatch_with(cli, &mut backend, &mut output));
    assert_eq!(result, Ok(0));
    assert!(output.is_empty());
    if mode == "loop-startup-hang" {
        // Stopped inside the startup listing: no turn, no lap.
        assert_eq!(seen.directories.load(Ordering::SeqCst), 1);
        assert_eq!(seen.connect.load(Ordering::SeqCst), 0);
        return;
    }
    // One adapter for the process, one directory read per lap, and a fresh
    // connection for each of the (at least two) turns.
    assert_eq!(seen.model.load(Ordering::SeqCst), 1);
    assert!(seen.directories.load(Ordering::SeqCst) >= 2);
    assert!(seen.connect.load(Ordering::SeqCst) >= 2);
}

#[test]
fn the_fixed_filter_passes_only_the_three_runner_targets() {
    // Arrange
    let logs = Captured::default();
    let _guard = logs.install();
    // Act: one event per target and level that must pass or be dropped.
    tracing::warn!(target: supervisor::REJECTION_LOG_TARGET, "rejection-warn-passes");
    tracing::info!(target: supervisor::REJECTION_LOG_TARGET, "rejection-info-dropped");
    tracing::warn!(target: openai::PROVIDER_LOG_TARGET, "provider-warn-passes");
    tracing::info!(target: openai::PROVIDER_LOG_TARGET, "provider-info-dropped");
    tracing::info!(target: runloop::LOOP_LOG_TARGET, "loop-info-passes");
    tracing::debug!(target: runloop::LOOP_LOG_TARGET, "loop-debug-dropped");
    tracing::error!(target: "rmcp", "other-target-dropped");
    tracing::error!("default-target-dropped");
    // Assert
    let text = logs.text();
    for passed in [
        "rejection-warn-passes",
        "provider-warn-passes",
        "loop-info-passes",
    ] {
        assert!(text.contains(passed), "{passed} missing: {text}");
    }
    assert!(!text.contains("dropped"), "{text}");
}
