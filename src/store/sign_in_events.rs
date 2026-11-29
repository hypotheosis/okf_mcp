//! The sign-in audit (spec "Logging and audit"): one row per attempt,
//! shown to the user and to admins, pruned after 90 days. Recording also
//! writes the `info` log line, so the two never disagree. Secrets are never
//! part of an event.

use std::net::IpAddr;

use chrono::{DateTime, Utc};
use sqlx::{PgConnection, PgPool};

use crate::error::OkfError;
use crate::store::decode_column;
use crate::telemetry::metrics::closed_set;
use crate::telemetry::subscriber::split_event;

/// How someone tried to sign in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    /// Email and password.
    Password,
    /// A passkey (WebAuthn).
    Passkey,
    /// A linked OIDC identity.
    Oidc,
    /// A setup link (the first sign-in).
    Setup,
}

closed_set!(Method: Password, Passkey, Oidc, Setup);

/// How the attempt ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// Signed in.
    Ok,
    /// Refused.
    Failed,
    /// Refused because the account is locked.
    Locked,
}

closed_set!(Outcome: Ok, Failed, Locked);

impl Method {
    /// The `sign_in_events.method` spelling.
    ///
    /// # Returns
    /// `"password"`, `"passkey"`, `"oidc"` or `"setup"`.
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(
            uninstrumented_fn,
            reason = "trivial accessor or conversion: maps a value, no I/O"
        )
    )]
    pub fn as_str(self) -> &'static str {
        match self {
            Method::Password => "password",
            Method::Passkey => "passkey",
            Method::Oidc => "oidc",
            Method::Setup => "setup",
        }
    }

    /// Reads a stored spelling.
    ///
    /// # Arguments
    /// * `text` - a `sign_in_events.method` value.
    ///
    /// # Returns
    /// The method, or `None` for an unknown spelling.
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(
            uninstrumented_fn,
            reason = "trivial accessor or conversion: maps a value, no I/O"
        )
    )]
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "password" => Some(Method::Password),
            "passkey" => Some(Method::Passkey),
            "oidc" => Some(Method::Oidc),
            "setup" => Some(Method::Setup),
            _ => None,
        }
    }
}

impl Outcome {
    /// The `sign_in_events.outcome` spelling.
    ///
    /// # Returns
    /// `"ok"`, `"failed"` or `"locked"`.
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(
            uninstrumented_fn,
            reason = "trivial accessor or conversion: maps a value, no I/O"
        )
    )]
    pub fn as_str(self) -> &'static str {
        match self {
            Outcome::Ok => "ok",
            Outcome::Failed => "failed",
            Outcome::Locked => "locked",
        }
    }

    /// Reads a stored spelling.
    ///
    /// # Arguments
    /// * `text` - a `sign_in_events.outcome` value.
    ///
    /// # Returns
    /// The outcome, or `None` for an unknown spelling.
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(
            uninstrumented_fn,
            reason = "trivial accessor or conversion: maps a value, no I/O"
        )
    )]
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "ok" => Some(Outcome::Ok),
            "failed" => Some(Outcome::Failed),
            "locked" => Some(Outcome::Locked),
            _ => None,
        }
    }
}

/// One recorded attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignInEvent {
    /// How.
    pub method: Method,
    /// With what result.
    pub outcome: Outcome,
    /// From where, when known.
    pub ip: Option<IpAddr>,
    /// When (server clock).
    pub at: DateTime<Utc>,
}

/// One sign-in attempt to record.
#[derive(Debug, Clone, Copy)]
pub struct Attempt<'a> {
    /// The user, when the attempt named a known one (`None` for an unknown
    /// email: the row is kept for counting, shown to nobody).
    pub user_id: Option<&'a str>,
    /// How.
    pub method: Method,
    /// With what result.
    pub outcome: Outcome,
    /// The client address, when known.
    pub ip: Option<IpAddr>,
    /// When (server clock).
    pub now: DateTime<Utc>,
}

/// Records an attempt and logs it at `info`.
///
/// # Arguments
/// * `pool` - the database.
/// * `user_id` - the user, when the attempt named a known one (`None` for
///   an unknown email: the row is kept for counting, shown to nobody).
/// * `method` - how.
/// * `outcome` - with what result.
/// * `ip` - the client address, when known.
/// * `now` - when (server clock).
///
/// # Errors
/// [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "sign_in_events.record"))]
pub async fn record(
    pool: &PgPool,
    user_id: Option<&str>,
    method: Method,
    outcome: Outcome,
    ip: Option<IpAddr>,
    now: DateTime<Utc>,
) -> Result<(), OkfError> {
    let attempt = Attempt {
        user_id,
        method,
        outcome,
        ip,
        now,
    };
    let mut conn = pool.acquire().await?;
    record_in(&mut conn, &attempt).await
}

/// [`record`], inside the caller's transaction: a successful sign-in
/// records its event in the transaction that starts its session, so
/// nothing that can block or fail runs after that commit.
///
/// # Arguments
/// * `conn` - the caller's connection or transaction (`&mut tx`).
/// * `attempt` - what to record.
///
/// # Errors
/// [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "sign_in_events.record_in"))]
pub async fn record_in(conn: &mut PgConnection, attempt: &Attempt<'_>) -> Result<(), OkfError> {
    split_event!(
        info,
        { user_id = attempt.user_id.unwrap_or("-"), method = attempt.method.as_str(), outcome = attempt.outcome.as_str(), },
        { ip = attempt
            .ip
            .map(|address| address.to_string())
            .as_deref()
            .unwrap_or("-"), },
        "sign-in attempt"
    );
    // The address goes in as text and is cast to `inet` by Postgres, so no
    // sqlx network-type feature is needed.
    sqlx::query(
        "INSERT INTO sign_in_events (user_id, method, outcome, ip, at) \
         VALUES ($1, $2, $3, $4::inet, $5)",
    )
    .bind(attempt.user_id)
    .bind(attempt.method.as_str())
    .bind(attempt.outcome.as_str())
    .bind(attempt.ip.map(|address| address.to_string()))
    .bind(attempt.now)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// A user's most recent attempts, newest first.
///
/// # Arguments
/// * `pool` - the database.
/// * `user` - the user's name.
/// * `limit` - how many at most.
///
/// # Returns
/// The events.
///
/// # Errors
/// [`OkfError::UnknownName`]; [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "sign_in_events.recent"))]
pub async fn recent(pool: &PgPool, user: &str, limit: i64) -> Result<Vec<SignInEvent>, OkfError> {
    let user_id = crate::store::users::id_by_name(pool, user).await?;
    // `host(ip)` is the address as text without a prefix length.
    let rows: Vec<(String, String, Option<String>, DateTime<Utc>)> = sqlx::query_as(
        "SELECT method, outcome, host(ip), at FROM sign_in_events \
         WHERE user_id = $1 ORDER BY at DESC, id DESC LIMIT $2",
    )
    .bind(&user_id)
    .bind(limit)
    .fetch_all(pool)
    .await?;
    rows.into_iter()
        .map(|(method, outcome, ip, at)| {
            // The table's CHECK constraints admit only these spellings.
            Ok(SignInEvent {
                method: decode_column(Method::parse(&method), "sign_in_events.method")?,
                outcome: decode_column(Outcome::parse(&outcome), "sign_in_events.outcome")?,
                ip: ip.and_then(|text| text.parse().ok()),
                at,
            })
        })
        .collect()
}

/// Deletes events from before `before` (the hourly prune passes 90 days ago).
///
/// # Arguments
/// * `pool` - the database.
/// * `before` - the cutoff.
///
/// # Returns
/// How many were deleted.
///
/// # Errors
/// [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "sign_in_events.prune"))]
pub async fn prune(pool: &PgPool, before: DateTime<Utc>) -> Result<u64, OkfError> {
    Ok(sqlx::query("DELETE FROM sign_in_events WHERE at < $1")
        .bind(before)
        .execute(pool)
        .await?
        .rows_affected())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::test_db;
    use crate::store::users::tests::seed_user;
    use chrono::TimeDelta;

    fn now() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-11-12T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
    }

    #[test]
    fn spellings_round_trip() {
        for method in [
            Method::Password,
            Method::Passkey,
            Method::Oidc,
            Method::Setup,
        ] {
            assert_eq!(Method::parse(method.as_str()), Some(method));
        }
        for outcome in [Outcome::Ok, Outcome::Failed, Outcome::Locked] {
            assert_eq!(Outcome::parse(outcome.as_str()), Some(outcome));
        }
        assert_eq!(Method::parse("magic"), None);
    }

    /// Design, Postgres row of the span table: a store function's own span
    /// says it is PostgreSQL and names its operation from a constant, and
    /// never carries SQL text or bind values.
    #[tokio::test]
    async fn a_store_span_names_the_database_and_the_operation_and_no_sql() {
        use crate::telemetry::config::LogFormat;
        use crate::telemetry::subscriber::capture::{attribute, Observer};

        let db = test_db().await;
        let ip: IpAddr = "192.0.2.77".parse().unwrap();
        let observer = Observer::start("off", "trace", "off", LogFormat::Text);

        record(
            &db.pool,
            None,
            Method::Password,
            Outcome::Failed,
            Some(ip),
            now(),
        )
        .await
        .unwrap();
        let observed = observer.finish();

        let spans = observed.spans_named("record");
        assert_eq!(spans.len(), 1, "{:?}", observed.spans);
        let text = |key: &str| attribute(spans[0], key).map(ToString::to_string);
        assert_eq!(text("db.system.name").as_deref(), Some("postgresql"));
        assert_eq!(
            text("db.operation.name").as_deref(),
            Some("sign_in_events.record")
        );
        let exported = observed.exported_text();
        for sql in ["INSERT", "SELECT", "sign_in_events (", "$1", "192.0.2.77"] {
            assert!(!exported.contains(sql), "{sql} in {exported}");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn recent_is_newest_first_limited_and_keeps_the_address() {
        let db = test_db().await;
        let alice = seed_user(&db.pool, "alice", None).await;
        let ip: IpAddr = "192.0.2.7".parse().unwrap();
        record(
            &db.pool,
            Some(&alice.id),
            Method::Password,
            Outcome::Failed,
            Some(ip),
            now(),
        )
        .await
        .unwrap();
        let later = now() + TimeDelta::minutes(1);
        record(
            &db.pool,
            Some(&alice.id),
            Method::Passkey,
            Outcome::Ok,
            None,
            later,
        )
        .await
        .unwrap();
        record(
            &db.pool,
            None,
            Method::Password,
            Outcome::Failed,
            Some(ip),
            later,
        )
        .await
        .unwrap();

        let all = recent(&db.pool, "alice", 10).await.unwrap();
        let one = recent(&db.pool, "alice", 1).await.unwrap();

        assert_eq!(
            all,
            [
                SignInEvent {
                    method: Method::Passkey,
                    outcome: Outcome::Ok,
                    ip: None,
                    at: later
                },
                SignInEvent {
                    method: Method::Password,
                    outcome: Outcome::Failed,
                    ip: Some(ip),
                    at: now()
                },
            ]
        );
        assert_eq!(one.len(), 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_unknown_user_is_unknown_name_and_prune_drops_old_events() {
        let db = test_db().await;
        let alice = seed_user(&db.pool, "alice", None).await;
        record(
            &db.pool,
            Some(&alice.id),
            Method::Setup,
            Outcome::Ok,
            None,
            now(),
        )
        .await
        .unwrap();

        let unknown = recent(&db.pool, "nobody", 10).await;
        let kept = prune(&db.pool, now()).await.unwrap();
        let pruned = prune(&db.pool, now() + TimeDelta::seconds(1))
            .await
            .unwrap();

        assert!(matches!(
            unknown,
            Err(OkfError::UnknownName { noun: "user", .. })
        ));
        assert_eq!((kept, pruned), (0, 1));
    }

    /// Issue #642: a stored method or outcome that is not a known spelling is
    /// a database error, not a panic.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_corrupt_method_or_outcome_is_a_database_error() {
        let db = test_db().await;
        let alice = seed_user(&db.pool, "alice", None).await;
        record(
            &db.pool,
            Some(&alice.id),
            Method::Password,
            Outcome::Ok,
            None,
            now(),
        )
        .await
        .unwrap();
        crate::store::drop_check_constraints(&db.pool, "sign_in_events").await;

        // Each round corrupts one column, reads, then puts the column right.
        for (column, bad, good, set) in [
            (
                "method",
                "bogus-method",
                "password",
                "UPDATE sign_in_events SET method = $1",
            ),
            (
                "outcome",
                "bogus-outcome",
                "ok",
                "UPDATE sign_in_events SET outcome = $1",
            ),
        ] {
            sqlx::query(set).bind(bad).execute(&db.pool).await.unwrap();

            let result = recent(&db.pool, "alice", 10).await;

            crate::store::assert_decode_error(result, &format!("sign_in_events.{column}"), bad);
            sqlx::query(set).bind(good).execute(&db.pool).await.unwrap();
        }
    }
}
