//! `okf-mcp attachments purge`, `purge-status` and `purge-resume` (plan
//! Task 15, spec Decision 23): the operator's purge of one digest, for a
//! legal request, over every catalog that holds it.
//!
//! The command line acts as the operator, with no user, as `okf-mcp unlock`
//! does. It calls the same `attachments::admin_purge` functions as the REST
//! route (`src/http/api/attachments.rs`). It needs a server's state (the
//! buckets and the readiness transition), so it loads an `App`, as an
//! import with attachments does.

use std::sync::Arc;

use anyhow::Context;
use sqlx::PgPool;
use uuid::Uuid;

use super::AttachmentsCommand;
use crate::app::App;
use crate::attachments::admin_purge::{self, Aim, Ask, Outcome};
use crate::attachments::manifest::Digest;
use crate::clock::Clock;
use crate::config::Config;
use crate::store::attachment_purges;
use crate::store::audit::AuditActor;

/// Runs `okf-mcp attachments ...`.
///
/// # Arguments
/// * `pool` - the migrated database.
/// * `config` - the loaded configuration; `[attachments]` must be enabled.
/// * `clock` - the server clock.
/// * `command` - which subcommand.
///
/// # Returns
/// The text to print: the outcome as JSON.
///
/// # Errors
/// Attachments disabled; a bad digest, request id or reason; and every error
/// of `admin_purge::start` and `drive`.
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn attachments(
    pool: &PgPool,
    config: &Config,
    clock: Arc<dyn Clock>,
    command: AttachmentsCommand,
) -> anyhow::Result<String> {
    anyhow::ensure!(
        config.attachments.enabled,
        "attachments are not enabled: set `[attachments] enabled = true`"
    );
    // Boxed: these futures are large (tools/agentic/lessons.md).
    let app = Box::pin(App::load(pool.clone(), config.clone(), clock))
        .await
        .context("load the settings")?;
    let outcome = match command {
        AttachmentsCommand::Purge {
            reason,
            sha256,
            catalog,
            path,
        } => {
            let aim = match (sha256.as_deref(), catalog.as_deref(), path.as_deref()) {
                (Some(text), None, None) => Aim::Digest(Digest::parse(text)?),
                (None, Some(catalog), Some(path)) => Aim::Path { catalog, path },
                _ => anyhow::bail!("give either --sha256, or --catalog with --path"),
            };
            let ask = Ask {
                reason: &reason,
                aim,
            };
            Box::pin(admin_purge::start(&app, &AuditActor::cli(), ask)).await?
        }
        AttachmentsCommand::PurgeResume { id } => {
            Box::pin(admin_purge::drive(&app, parse_id(&id)?)).await?
        }
        AttachmentsCommand::PurgeStatus { id } => {
            let id = parse_id(&id)?;
            let progress = attachment_purges::progress(pool, id)
                .await?
                .with_context(|| format!("no admin purge {id}"))?;
            return Ok(format!("{}\n", serde_json::to_string_pretty(&progress)?));
        }
    };
    render(&outcome)
}

/// The request id as a UUID.
#[tracing::instrument(level = "trace", skip_all)]
fn parse_id(text: &str) -> anyhow::Result<Uuid> {
    Uuid::parse_str(text).with_context(|| format!("{text:?} is not a purge request id"))
}

/// The outcome as pretty JSON and a newline.
#[tracing::instrument(level = "trace", skip_all)]
fn render(outcome: &Outcome) -> anyhow::Result<String> {
    Ok(format!("{}\n", serde_json::to_string_pretty(outcome)?))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use clap::Parser;

    use super::attachments;
    use crate::attachments::admin_purge_tests::{digest_of, manifest_in, world, PIC};
    use crate::attachments::manifest::Manifest;
    use crate::attachments::testing::enabled_config;
    use crate::cli::{AttachmentsCommand, Cli, Command};
    use crate::clock::SystemClock;
    use crate::config::Config;
    use crate::store::audit::testing::entries;

    /// Parses `okf-mcp attachments <args>` into its subcommand.
    fn parse(args: &[&str]) -> Result<AttachmentsCommand, clap::Error> {
        let argv = ["okf-mcp", "attachments"]
            .into_iter()
            .chain(args.iter().copied());
        Cli::try_parse_from(argv).map(|cli| match cli.command {
            Some(Command::Attachments(command)) => command,
            other => panic!("not an attachments command: {other:?}"),
        })
    }

    #[test]
    fn purge_takes_a_digest_or_a_catalog_with_a_path_and_always_a_reason() {
        let digest = "0".repeat(64);
        assert!(matches!(
            parse(&["purge", "--reason", "r", "--sha256", &digest]),
            Ok(AttachmentsCommand::Purge {
                sha256: Some(_),
                ..
            })
        ));
        assert!(matches!(
            parse(&[
                "purge",
                "--reason",
                "r",
                "--catalog",
                "pg",
                "--path",
                "/a.files/x.txt"
            ]),
            Ok(AttachmentsCommand::Purge {
                catalog: Some(_),
                path: Some(_),
                ..
            })
        ));
        for refused in [
            vec!["purge", "--sha256", &digest],
            vec![
                "purge",
                "--reason",
                "r",
                "--sha256",
                &digest,
                "--catalog",
                "pg",
            ],
            vec!["purge", "--reason", "r", "--catalog", "pg"],
            vec!["purge", "--reason", "r", "--path", "/a.files/x.txt"],
        ] {
            assert!(parse(&refused).is_err(), "{refused:?}");
        }
        assert!(matches!(
            parse(&["purge-status", "abc"]),
            Ok(AttachmentsCommand::PurgeStatus { .. })
        ));
        assert!(matches!(
            parse(&["purge-resume", "abc"]),
            Ok(AttachmentsCommand::PurgeResume { .. })
        ));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_command_refuses_while_attachments_are_disabled_and_writes_nothing() {
        let w = world().await;
        let command = AttachmentsCommand::Purge {
            reason: "r".to_string(),
            sha256: Some(digest_of(PIC).to_string()),
            catalog: None,
            path: None,
        };

        let result = attachments(
            w.fx.test.app.accounts().executor(),
            &Config::default(),
            Arc::new(SystemClock),
            command,
        )
        .await;

        let error = result.expect_err("refused").to_string();
        assert!(error.contains("attachments are not enabled"), "{error}");
        assert_eq!(
            crate::attachments::admin_purge_tests::account_count(
                &w,
                "SELECT count(*) FROM attachment_admin_purges"
            )
            .await,
            0
        );
        assert!(crate::attachments::admin_purge_tests::is_live(
            &manifest_in(&w, "pg").await
        ));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_command_purges_as_the_operator_and_status_reads_the_request() {
        let w = world().await;
        let config = enabled_config(w.fx.dir.path());
        let pool = w.fx.test.app.accounts().executor();
        let command = AttachmentsCommand::Purge {
            reason: "court order 7".to_string(),
            sha256: Some(digest_of(PIC).to_string()),
            catalog: None,
            path: None,
        };

        let out = Box::pin(attachments(pool, &config, Arc::new(SystemClock), command))
            .await
            .expect("the purge");

        let printed: serde_json::Value = serde_json::from_str(&out).expect("JSON");
        assert_eq!(printed["completed"], true, "{out}");
        assert_eq!(printed["catalog_count"], 3);
        for name in ["pg", "pg2", "far"] {
            assert!(matches!(
                manifest_in(&w, name).await,
                Manifest::Purged { .. }
            ));
        }
        let recorded = entries(pool, "attachment.admin_purged").await;
        assert_eq!(recorded.len(), 3);
        assert!(recorded.iter().all(|entry| entry.source == "cli"));
        let id = printed["id"].as_str().expect("the id").to_string();
        let status = Box::pin(attachments(
            pool,
            &config,
            Arc::new(SystemClock),
            AttachmentsCommand::PurgeStatus { id },
        ))
        .await
        .expect("status");
        assert!(status.contains("\"completed\": true"), "{status}");
        let unknown = Box::pin(attachments(
            pool,
            &config,
            Arc::new(SystemClock),
            AttachmentsCommand::PurgeStatus {
                id: uuid::Uuid::new_v4().to_string(),
            },
        ))
        .await;
        assert!(unknown.is_err());
    }
}
