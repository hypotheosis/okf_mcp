//! TLS to Postgres (M7): with `sslmode=verify-full` the server connects
//! encrypted to a database whose certificate its CA signed, and refuses one
//! another CA signed. Needs Docker, like every database test. Certificates
//! are generated here, never checked in.

use std::io::Write;
use std::time::{Duration, Instant};

use rcgen::{BasicConstraints, CertificateParams, DnType, IsCa, Issuer, KeyPair};
use sqlx::postgres::PgPoolOptions;
use sqlx::{Connection, PgConnection};
use testcontainers_modules::postgres::Postgres;
use testcontainers_modules::testcontainers::{ContainerAsync, ContainerRequest, ImageExt};

// The Postgres helper, from the shared `support` module (compiled once in `tests/it.rs`).
use crate::support::pg;

/// Installs the copied key and certificate as the `postgres` user's
/// (Postgres refuses a key it does not own, and the copy is root's), then
/// hands over to the image's entrypoint with TLS on. `exec` keeps Postgres
/// as the container's main process.
///
/// The image's `docker-entrypoint.sh` runs any command that is not
/// `postgres` (or a `-flag`) as given, as root, so this script gets root for
/// `install -o postgres`; the nested `docker-entrypoint.sh postgres` then
/// initializes the database and drops to the `postgres` user itself.
const START_WITH_TLS: &str = "install -o postgres -g postgres -m 600 /tmp/server.key \
     /var/lib/postgresql/server.key \
     && install -o postgres -g postgres -m 644 /tmp/server.crt \
     /var/lib/postgresql/server.crt \
     && exec docker-entrypoint.sh postgres -c ssl=on \
     -c ssl_cert_file=/var/lib/postgresql/server.crt \
     -c ssl_key_file=/var/lib/postgresql/server.key";

/// A certificate authority: its certificate (PEM) and what signs with it.
struct Ca {
    /// The CA certificate, PEM-encoded: what a client trusts.
    pem: String,
    /// The CA's parameters and private key, which sign server certificates.
    /// `'static` is a Rust lifetime: the issuer owns its parameters rather
    /// than borrowing them, so it can live as long as the `Ca` does.
    issuer: Issuer<'static, KeyPair>,
}

/// Generates a self-signed CA whose subject's common name is `name`.
///
/// # Arguments
/// * `name` - the CA's common name; distinct per CA, so a failure names
///   which one it saw.
///
/// # Returns
/// The CA's certificate and its issuer.
fn new_ca(name: &str) -> Ca {
    let mut params = CertificateParams::new(Vec::<String>::new()).expect("no names is valid");
    params.distinguished_name.push(DnType::CommonName, name);
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let key = KeyPair::generate().expect("a CA key");
    let pem = params.self_signed(&key).expect("a CA certificate").pem();
    Ca {
        pem,
        issuer: Issuer::new(params, key),
    }
}

/// A certificate for `127.0.0.1` signed by `ca`, and its key.
///
/// # Arguments
/// * `ca` - the CA that signs the certificate.
///
/// # Returns
/// `(certificate, key)`, both PEM. rcgen turns the IP-literal name into an
/// IP subject alternative name, which `verify-full` checks against the host.
fn server_certificate(ca: &Ca) -> (String, String) {
    let mut params = CertificateParams::new(vec!["127.0.0.1".to_string()]).expect("an IP name");
    params
        .distinguished_name
        .push(DnType::CommonName, "okf-mcp test server");
    let key = KeyPair::generate().expect("a server key");
    let certificate = params
        .signed_by(&key, &ca.issuer)
        .expect("a signed certificate");
    (certificate.pem(), key.serialize_pem())
}

/// A request for `postgres:17-alpine` with TLS on, serving `certificate`
/// and `key`.
///
/// # Arguments
/// * `certificate` - the server certificate (PEM).
/// * `key` - its private key (PEM).
fn tls_request(certificate: &str, key: &str) -> ContainerRequest<Postgres> {
    pg::postgres_17()
        .with_copy_to("/tmp/server.crt", certificate.as_bytes().to_vec())
        .with_copy_to("/tmp/server.key", key.as_bytes().to_vec())
        .with_cmd(["sh", "-c", START_WITH_TLS])
}

/// Starts `postgres:17-alpine` with TLS on, serving `certificate` and `key`,
/// through the shared helper, so a failed start leaves no container behind.
///
/// # Arguments
/// * `certificate` - the server certificate (PEM).
/// * `key` - its private key (PEM).
///
/// # Returns
/// The container (dropping it stops the container) and its host port.
async fn postgres_with_tls(certificate: &str, key: &str) -> (ContainerAsync<Postgres>, u16) {
    let container = pg::start_with_retry(|| tls_request(certificate, key)).await;
    let port = container
        .get_host_port_ipv4(5432)
        .await
        .expect("the container's port");
    (container, port)
}

/// How long a started container may take to accept a TLS connection.
const TLS_READY_DEADLINE: Duration = Duration::from_secs(30);

/// How long one readiness probe may run, so a probe that hangs cannot use up
/// the whole deadline.
const TLS_PROBE_TIMEOUT: Duration = Duration::from_secs(5);

/// The pause between readiness probes.
const TLS_PROBE_PAUSE: Duration = Duration::from_millis(100);

/// Waits until the server on `port` completes a TLS handshake and reports its
/// session as encrypted, for at most `deadline`.
///
/// The container's "ready to accept connections" log line is not proof that
/// a client's first connection works: Docker's published port can refuse or
/// reset a connection for a moment after the start (#1213). The probe uses
/// `sslmode=require`, which encrypts but does not verify the certificate, so
/// it only waits for the server. It never judges the certificate: the test's
/// own `verify-full` connection, made once afterwards, does that, and a
/// certificate refusal is therefore never retried or swallowed.
///
/// When probes failed before one succeeded, one line on stderr lists those
/// errors (#1454): the nextest override for these tests keeps the output of a
/// passing test, so the cause of a start-up race is in the gate's saved log
/// instead of being thrown away. A first-probe success prints nothing.
///
/// # Arguments
/// * `port` - the container's published Postgres port.
/// * `deadline` - the most time to wait in all.
///
/// # Errors
/// A message naming what was waited for, how long, how many probes ran and the
/// last error, when no probe succeeded in time.
async fn wait_until_accepting_tls(port: u16, deadline: Duration) -> Result<(), String> {
    let url = format!("postgres://postgres:postgres@127.0.0.1:{port}/postgres?sslmode=require");
    let absorbed = wait_until_probe_succeeds(port, deadline, || async {
        let mut connection = PgConnection::connect(&url)
            .await
            .map_err(|error| format!("connect: {error}"))?;
        let encrypted: bool =
            sqlx::query_scalar("SELECT ssl FROM pg_stat_ssl WHERE pid = pg_backend_pid()")
                .fetch_one(&mut connection)
                .await
                .map_err(|error| format!("read pg_stat_ssl: {error}"))?;
        if encrypted {
            Ok(())
        } else {
            Err("the session is not encrypted".to_string())
        }
    })
    .await?;
    if !absorbed.is_empty() {
        eprintln!("{}", absorbed_errors_line(port, &absorbed));
    }
    Ok(())
}

/// The stderr line for the errors a successful wait absorbed.
fn absorbed_errors_line(port: u16, absorbed: &[String]) -> String {
    format!(
        "tls readiness: the server on port {port} failed {} probe(s) before it accepted one: {}",
        absorbed.len(),
        absorbed.join(" | ")
    )
}

/// Runs `probe` until it succeeds, for at most `deadline`, and returns the
/// errors of the probes that failed first (empty when the first one passed).
///
/// # Errors
/// The timeout message of [`wait_until_accepting_tls`] when no probe succeeds
/// in time.
async fn wait_until_probe_succeeds<F, Fut>(
    port: u16,
    deadline: Duration,
    mut probe: F,
) -> Result<Vec<String>, String>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<(), String>>,
{
    let started = Instant::now();
    let mut absorbed: Vec<String> = Vec::new();
    loop {
        // No probe starts, and no pause runs, past the budget: each is capped
        // at the time left, so the wait ends at the deadline plus scheduling
        // slack only.
        let remaining = deadline.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            return Err(format!(
                "the server on port {port} did not accept a TLS connection \
                 (sslmode=require) within {deadline:?}; {} probe(s), last error: {}",
                absorbed.len(),
                absorbed.last().map_or("no probe ran", String::as_str)
            ));
        }
        let probe_limit = TLS_PROBE_TIMEOUT.min(remaining);
        match tokio::time::timeout(probe_limit, probe()).await {
            Ok(Ok(())) => return Ok(absorbed),
            Ok(Err(error)) => absorbed.push(error),
            Err(_) => absorbed.push(format!("probe timed out after {probe_limit:?}")),
        }
        tokio::time::sleep(TLS_PROBE_PAUSE.min(deadline.saturating_sub(started.elapsed()))).await;
    }
}

/// Writes `pem` to a temporary file, which is removed when the handle drops
/// (Rust runs the cleanup in `Drop`, like a context manager's `__exit__`).
fn pem_file(pem: &str) -> tempfile::NamedTempFile {
    let mut file = tempfile::NamedTempFile::new().expect("a temporary file");
    file.write_all(pem.as_bytes()).expect("write the CA");
    file
}

/// A URL for the container on `port` with `sslmode=verify-full`, trusting
/// the CA certificate in the file `root`.
fn verify_full_url(port: u16, root: &std::path::Path) -> String {
    format!(
        "postgres://postgres:postgres@127.0.0.1:{port}/postgres\
         ?sslmode=verify-full&sslrootcert={}",
        root.display()
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn verify_full_connects_encrypted_to_a_server_its_ca_signed() {
    let ca = new_ca("okf-mcp test CA");
    let (certificate, key) = server_certificate(&ca);
    let (_container, port) = postgres_with_tls(&certificate, &key).await;
    wait_until_accepting_tls(port, TLS_READY_DEADLINE)
        .await
        .expect("the TLS server becomes ready");
    let root = pem_file(&ca.pem);

    let pool = PgPoolOptions::new()
        .max_connections(1)
        .connect(&verify_full_url(port, root.path()))
        .await
        .expect("connect with verify-full");
    let encrypted: bool =
        sqlx::query_scalar("SELECT ssl FROM pg_stat_ssl WHERE pid = pg_backend_pid()")
            .fetch_one(&pool)
            .await
            .expect("read pg_stat_ssl");

    assert!(encrypted, "the connection is not encrypted");
}

#[tokio::test(flavor = "multi_thread")]
async fn verify_full_refuses_a_server_another_ca_signed() {
    let ca = new_ca("okf-mcp test CA");
    let stranger = new_ca("okf-mcp stranger CA");
    let (certificate, key) = server_certificate(&ca);
    let (_container, port) = postgres_with_tls(&certificate, &key).await;
    // Wait for the server only (the probe does not check the certificate), so
    // the refusal below is the certificate's, not a start-up race's.
    wait_until_accepting_tls(port, TLS_READY_DEADLINE)
        .await
        .expect("the TLS server becomes ready");
    let root = pem_file(&stranger.pem);

    let refused = PgPoolOptions::new()
        .max_connections(1)
        .connect(&verify_full_url(port, root.path()))
        .await;

    // Refused for the certificate, not for any reason: a refused or dropped
    // connection must not pass. sqlx reports rustls's verdict as an I/O
    // error during the handshake, so the check reads rustls's name for it.
    // `{error:?}` is the `Debug` form (like Python's `repr`): if a dependency
    // bump changes the wording, the failure shows the whole error chain.
    let error = refused.expect_err("connected to a server the CA did not sign");
    assert!(
        error.to_string().contains("UnknownIssuer"),
        "refused for another reason than the certificate's issuer: {error} ({error:?})"
    );
}

#[tokio::test]
async fn the_wait_returns_the_errors_it_absorbed_and_nothing_on_a_first_pass() {
    let clean = wait_until_probe_succeeds(1, Duration::from_secs(5), || async { Ok(()) }).await;
    assert_eq!(clean, Ok(Vec::new()));

    let mut calls = 0_u32;
    let absorbed = wait_until_probe_succeeds(1, Duration::from_secs(5), || {
        calls += 1;
        let call = calls;
        async move {
            if call < 3 {
                Err(format!("connect: reset {call}"))
            } else {
                Ok(())
            }
        }
    })
    .await;

    assert_eq!(
        absorbed,
        Ok(vec![
            "connect: reset 1".to_string(),
            "connect: reset 2".to_string()
        ])
    );
    let line = absorbed_errors_line(7, &absorbed.expect("absorbed"));
    assert!(
        line.contains("port 7 failed 2 probe(s)")
            && line.contains("connect: reset 1 | connect: reset 2"),
        "{line}"
    );
}

#[tokio::test]
async fn the_wait_still_times_out_naming_the_probes_and_the_last_error() {
    let error = wait_until_probe_succeeds(9, Duration::from_millis(250), || async {
        Err::<(), _>("connect: refused".to_string())
    })
    .await
    .expect_err("never ready");

    assert!(
        error.contains("port 9") && error.contains("probe(s), last error: connect: refused"),
        "{error}"
    );
}

/// A customized start (copied files, a command) that times out leaves no
/// container behind: Docker created it and copied the files before the
/// timeout fired, so without the cleanup it would leak.
///
/// The start's own failure only has to be a timeout of some stage: a loaded
/// Docker can run a zero-length budget out during the pull, create or copy
/// before the wait stage is reached (issue #481). What the test proves is the
/// second assertion.
#[tokio::test(flavor = "multi_thread")]
async fn a_timed_out_tls_start_leaves_no_container() {
    let ca = new_ca("okf-mcp timeout CA");
    let (certificate, key) = server_certificate(&ca);
    let label = pg::unique_start_label();
    let request = tls_request(&certificate, &key).with_startup_timeout(std::time::Duration::ZERO);

    let started = pg::start_labelled(request, &label).await;

    // `.err()` keeps the error and drops the container, which has no `Debug`.
    let error = started.err();
    assert!(
        error.as_ref().is_some_and(pg::is_timeout_class),
        "the start did not fail with a timeout-class error: {error:?}"
    );
    assert!(pg::labelled_containers(&label).await.unwrap().is_empty());
}

/// The zero-timeout test's predicate takes the timeouts a loaded start can
/// end in and refuses everything else, so it cannot turn into "any error".
#[test]
fn only_timeout_class_errors_pass_the_zero_timeout_check() {
    use testcontainers_modules::testcontainers::core::error::WaitContainerError;
    use testcontainers_modules::testcontainers::TestcontainersError;

    let timed_out = |message: &str| TestcontainersError::other(message.to_string());

    assert!(pg::is_timeout_class(&TestcontainersError::WaitContainer(
        WaitContainerError::StartupTimeout
    )));
    assert!(pg::is_timeout_class(&TestcontainersError::Io(
        std::io::ErrorKind::TimedOut.into()
    )));
    assert!(pg::is_timeout_class(&timed_out(
        "request timed out; removing its container also failed: gone"
    )));
    assert!(!pg::is_timeout_class(&TestcontainersError::Io(
        std::io::ErrorKind::NotFound.into()
    )));
    assert!(!pg::is_timeout_class(&TestcontainersError::WaitContainer(
        WaitContainerError::Unhealthy
    )));
    assert!(!pg::is_timeout_class(&timed_out("no such image")));
}

/// A start is retried only for a timeout or a Docker port refusal that clears
/// on its own; a missing image or a bad request fails on the first attempt.
#[test]
fn only_transient_docker_start_errors_are_retried() {
    use testcontainers_modules::testcontainers::TestcontainersError;

    let other = |message: &str| TestcontainersError::other(message.to_string());

    for transient in [
        "driver failed programming external connectivity: listen tcp 0.0.0.0:32771: \
         bind: address already in use",
        "Bind for 0.0.0.0:32771 failed: port is already allocated",
        "Error response from daemon: failed to program external connectivity on endpoint",
        "failed to set up container networking: driver failed programming external \
         connectivity on endpoint bold_lumiere",
        "request timed out",
    ] {
        assert!(
            pg::is_transient_start_error(&other(transient)),
            "{transient}"
        );
    }
    assert!(pg::is_transient_start_error(&TestcontainersError::Io(
        std::io::ErrorKind::TimedOut.into()
    )));
    for permanent in [
        "no such image: postgres:0",
        "invalid reference format",
        "denied",
    ] {
        assert!(
            !pg::is_transient_start_error(&other(permanent)),
            "{permanent}"
        );
    }
    assert!(!pg::is_transient_start_error(&TestcontainersError::Io(
        std::io::ErrorKind::NotFound.into()
    )));
}

/// The retry pause doubles from 1 s, is capped at 8 s, gains at most a quarter
/// of itself as jitter, stops after the last attempt and never takes a start's
/// pauses past the budget.
#[test]
fn start_retry_pauses_double_cap_and_stay_within_the_budget() {
    use std::time::Duration;

    let secs = Duration::from_secs;
    // Arrange: the nominal pauses, and the most jitter each may add.
    let nominal = [1, 2, 4, 8, 8];
    for seed in [0, 1, 7, u64::MAX, 0xDEAD_BEEF] {
        let mut slept = Duration::ZERO;
        for (index, base) in nominal.iter().enumerate() {
            let attempt = u32::try_from(index).expect("small") + 1;
            // Act
            let pause = pg::retry_pause(attempt, seed, slept).expect("a retry is left");
            // Assert
            assert!(pause >= secs(*base), "attempt {attempt}: {pause:?}");
            assert!(
                pause <= secs(*base) + secs(*base) / 4,
                "attempt {attempt}: {pause:?}"
            );
            slept += pause;
        }
        assert!(slept <= secs(30), "total {slept:?}");
        // The sixth failure is the last attempt: no pause.
        assert_eq!(pg::retry_pause(6, seed, slept), None);
    }
    // Different seeds give different jitter somewhere, the same seed the same.
    assert_eq!(
        pg::retry_pause(3, 5, Duration::ZERO),
        pg::retry_pause(3, 5, Duration::ZERO)
    );
    assert!((0..64)
        .any(|seed| pg::retry_pause(4, seed, Duration::ZERO)
            != pg::retry_pause(4, 0, Duration::ZERO)));
    // A pause that would pass the budget is refused.
    assert_eq!(pg::retry_pause(2, 0, secs(29)), None);
    assert!(pg::retry_pause(2, 0, secs(1)).is_some());
}

/// The readiness wait is bounded and says what it waited for: against a port
/// nothing listens on it gives up at the deadline with a specific message
/// instead of hanging or passing.
#[tokio::test]
async fn the_tls_readiness_wait_gives_up_with_a_specific_message() {
    // Bind to get a free port, then close it so nothing listens there.
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .expect("a free port")
        .local_addr()
        .expect("its address")
        .port();
    let started = Instant::now();

    let error = wait_until_accepting_tls(port, Duration::from_millis(300))
        .await
        .expect_err("nothing listens, so the wait cannot succeed");

    assert!(
        started.elapsed() < Duration::from_millis(300) + WAIT_MARGIN,
        "{error}"
    );
    assert!(
        error.contains(&format!("port {port}"))
            && error.contains("sslmode=require")
            && error.contains("300ms")
            && error.contains("last error: connect:"),
        "the failure does not say what was waited for: {error}"
    );
}

/// The most the wait may run past its deadline: scheduling slack only, since
/// no probe or pause is allowed to start past the budget.
const WAIT_MARGIN: Duration = Duration::from_millis(250);

/// A probe that stalls (a server that accepts the connection and never
/// answers the TLS request) must not stretch the wait past its deadline: the
/// probe is cut at the time left, not at its own 5 s cap.
#[tokio::test]
async fn a_stalled_tls_probe_does_not_outlast_the_deadline() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("a local listener");
    let port = listener.local_addr().expect("its address").port();
    // Accept and hold the connection open without a word. Keeping the stream
    // alive in the task (not dropping it) is what makes the probe stall.
    let holder = tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((stream, _)) = listener.accept().await {
            held.push(stream);
        }
    });
    let deadline = Duration::from_millis(400);
    let started = Instant::now();

    let error = wait_until_accepting_tls(port, deadline)
        .await
        .expect_err("a server that never answers cannot pass");
    let elapsed = started.elapsed();
    holder.abort();

    assert!(
        elapsed < deadline + WAIT_MARGIN,
        "the wait ran {elapsed:?} for a {deadline:?} deadline: {error}"
    );
    assert!(error.contains("probe timed out"), "{error}");
}
