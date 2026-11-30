//! The start-up Redis ACL check, end to end (issue #909). `App::load_with_metrics`
//! runs `shared::limits::check` right after it connects to Redis, so a `[redis]` user
//! without `+time` is found at start-up: the error is logged and `/healthz` reports
//! `"rate_limits": "degraded"`, with the status unchanged. Granting `+time` and making a
//! limiter call flips it to `"shared"`.
//!
//! A test binary of its own: `App::load_with_metrics` reads the Redis URL from the
//! process environment, which this test sets (the `it` binary's servers all hand the app a
//! connected `Redis` instead, so they never run the start-up check).

mod support;

use std::io;
use std::sync::{Arc, Mutex};

use okf_mcp::app::App;
use okf_mcp::clock::SystemClock;
use okf_mcp::config::Config;
use okf_mcp::telemetry::metrics::Metrics;
use tokio_util::sync::CancellationToken;
use tracing_subscriber::fmt::writer::MakeWriter;

use support::pg::TestDb;
use support::redis::{TestRedis, PRODUCTION_ACL, URL_VAR};
use support::server::{migrate_with_owner, redis_config};

/// A log writer that keeps what it is given, shared between clones.
#[derive(Clone, Default)]
struct Capture(Arc<Mutex<Vec<u8>>>);

impl Capture {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().expect("capture lock")).into_owned()
    }
}

struct CaptureWriter(Arc<Mutex<Vec<u8>>>);

impl io::Write for CaptureWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.lock().expect("capture lock").extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl<'a> MakeWriter<'a> for Capture {
    type Writer = CaptureWriter;

    fn make_writer(&'a self) -> Self::Writer {
        CaptureWriter(Arc::clone(&self.0))
    }
}

/// `GET /healthz` on `base`: the status code and the JSON body.
async fn healthz(base: &str) -> (u16, serde_json::Value) {
    let answer = reqwest::get(format!("{base}/healthz"))
        .await
        .expect("healthz answers");
    let status = answer.status().as_u16();
    (status, answer.json().await.expect("healthz is JSON"))
}

#[tokio::test(flavor = "multi_thread")]
async fn a_redis_user_without_time_is_degraded_at_start_up_until_it_is_granted() {
    let redis = TestRedis::start().await;
    let db = TestDb::start_migrated().await;
    migrate_with_owner(&db.pool).await;
    let user_url = redis.url_for_user(PRODUCTION_ACL).await;
    // Edition 2021, so `set_var` is a safe call; this binary has one test, so
    // nothing else reads the environment meanwhile.
    std::env::set_var(URL_VAR, &user_url);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let base = format!("http://{}", listener.local_addr().expect("address"));
    // `public_url` turns the password routes on, `/signin/forgot` among them.
    let config = Config {
        public_url: Some(base.clone()),
        redis: Some(redis_config(&redis)),
        ..Config::default()
    };

    // The log is captured only for the load: the thread's default subscriber
    // is this one while the guard lives, and the load is polled on this thread.
    let logs = Capture::default();
    let guard = tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .with_writer(logs.clone())
            .with_ansi(false)
            .finish(),
    );
    let app = App::load_with_metrics(
        db.pool.clone(),
        config,
        Arc::new(SystemClock),
        Metrics::global(),
    )
    .await
    .expect("the app loads: a user without +time does not refuse start-up");
    drop(guard);

    assert!(
        logs.text()
            .contains("the shared rate limiter's script cannot run on Redis"),
        "the start-up error is logged: {}",
        logs.text()
    );
    let shutdown = CancellationToken::new();
    let served = tokio::spawn(okf_mcp::http::serve_with(
        Arc::clone(&app),
        listener,
        shutdown.clone(),
        okf_mcp::http::ServeOptions { worker: false },
    ));

    let (status, body) = healthz(&base).await;
    assert_eq!(status, 200, "a degraded limiter never changes the status");
    assert_eq!(body["rate_limits"], "degraded", "{body}");
    assert_eq!(body["redis"], "ok", "Redis itself answers: {body}");

    redis.grant(&user_url, "+time").await;
    // A request through a shared limiter (the forgot-password limiter, per
    // address): the script runs now and the flag follows that call, so the
    // next `/healthz` needs no waiting.
    let forgot = reqwest::Client::new()
        .post(format!("{base}/signin/forgot"))
        .header("content-type", "application/x-www-form-urlencoded")
        .body("email=nobody%40example.com")
        .send()
        .await
        .expect("forgot answers");
    assert_ne!(
        forgot.status().as_u16(),
        429,
        "one request is within the limit"
    );
    let (status, body) = healthz(&base).await;
    assert_eq!(status, 200);
    assert_eq!(body["rate_limits"], "shared", "{body}");

    shutdown.cancel();
    served
        .await
        .expect("serve task")
        .expect("serve ends cleanly");
}
