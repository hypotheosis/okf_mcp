//! `okf-mcp buckets ...` and `okf-mcp stores set-bucket` (attachments plan,
//! Task 6). Each handler returns the text to print and calls the same store
//! function as its REST route (`src/http/api/buckets.rs`).

use chrono::{DateTime, Utc};
use sqlx::PgPool;

use super::{BucketArgs, BucketsCommand};
use crate::attachments::buckets::{BucketName, BucketRow, Buckets};
use crate::attachments::credentials::AwsAccess;
use crate::clock::format_timestamp;
use crate::store::audit::AuditActor;
use crate::store::buckets::{self, backend_str, download_str, BucketSummary};
use crate::stores::StoreName;

/// The registry the reachability check uses: this process's own, reading
/// credentials from the environment as the server does.
///
/// # Arguments
/// * `pool` - the migrated account database.
///
/// # Returns
/// A registry with nothing cached.
#[tracing::instrument(level = "trace", skip_all)]
fn registry(pool: &PgPool) -> Buckets {
    Buckets::new(
        pool.clone(),
        AwsAccess::aws(std::sync::Arc::new(|name| std::env::var(name).ok())),
    )
}

/// Runs `okf-mcp buckets ...`.
///
/// # Arguments
/// * `pool` - the migrated account database.
/// * `command` - which subcommand.
/// * `now` - the time a change is recorded at.
///
/// # Returns
/// The text to print.
///
/// # Errors
/// A bucket that is unknown, in use, malformed or unreachable, or a database
/// error.
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn buckets(
    pool: &PgPool,
    command: BucketsCommand,
    now: DateTime<Utc>,
) -> anyhow::Result<String> {
    // The command line has no principal: the operating-system user is the actor.
    let actor = AuditActor::cli();
    Ok(match command {
        BucketsCommand::List => buckets::summaries(pool)
            .await?
            .iter()
            .map(|summary| format_bucket(summary) + "\n")
            .collect(),
        BucketsCommand::Show { name } => {
            let summary = buckets::summary(pool, &name).await?;
            format!("{}\n", format_bucket(&summary))
        }
        BucketsCommand::Add { name, settings } => {
            let row = settings.into_row(name.clone())?;
            buckets::add(pool, &registry(pool), row, &actor, now).await?;
            format!("added bucket {name}\n")
        }
        BucketsCommand::Set { name, settings } => {
            let row = settings.into_row(name.clone())?;
            let (_, changed) = buckets::replace(pool, &registry(pool), row, &actor, now).await?;
            if changed {
                format!("changed bucket {name}\n")
            } else {
                format!("bucket {name} already has these settings\n")
            }
        }
        BucketsCommand::Remove { name } => {
            buckets::remove(pool, &name, &actor, now).await?;
            format!("removed bucket {name}\n")
        }
    })
}

/// Runs `okf-mcp stores set-bucket <store> <bucket|--none>`.
///
/// # Arguments
/// * `pool` - the migrated account database.
/// * `store` - the store.
/// * `bucket` - the bucket, or `None` for `default`.
/// * `now` - the time the change is recorded at.
///
/// # Returns
/// The text to print.
///
/// # Errors
/// An unknown store or bucket, or a database error.
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn set_store_bucket(
    pool: &PgPool,
    store: &StoreName,
    bucket: Option<&BucketName>,
    now: DateTime<Utc>,
) -> anyhow::Result<String> {
    let changed = buckets::set_store_bucket(pool, store, bucket, &AuditActor::cli(), now).await?;
    let target = bucket.map_or_else(
        || "the default bucket".to_string(),
        |b| format!("bucket {b}"),
    );
    Ok(if changed {
        format!(
            "catalogs created on store {store} now use {target} (existing catalogs keep theirs)\n"
        )
    } else {
        format!("store {store} already uses {target}\n")
    })
}

impl BucketArgs {
    /// The row these arguments describe for bucket `name`.
    ///
    /// # Arguments
    /// * `name` - the bucket's name.
    ///
    /// # Returns
    /// The row.
    ///
    /// # Errors
    /// An endpoint that is not a URL.
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(uninstrumented_fn, reason = "maps a value, no I/O")
    )]
    pub(super) fn into_row(self, name: BucketName) -> anyhow::Result<BucketRow> {
        let url = |text: Option<String>, flag: &str| {
            text.map(|text| {
                url::Url::parse(&text)
                    .map_err(|error| anyhow::anyhow!("--{flag} is not a URL: {error}"))
            })
            .transpose()
        };
        Ok(BucketRow {
            name,
            backend: self.backend,
            bucket: self.bucket,
            region: self.region,
            endpoint: url(self.endpoint, "endpoint")?,
            public_endpoint: url(self.public_endpoint, "public-endpoint")?,
            force_path_style: self.force_path_style,
            root: self.root,
            download: self.download,
            prefix: self.prefix,
            credential: self.credential,
        })
    }
}

/// One `buckets list` line, tab-separated: name, backend, where, download
/// mode, the credential reference (never a credential), how many catalogs and
/// which stores name it, and when it was added.
///
/// # Arguments
/// * `summary` - the bucket.
///
/// # Returns
/// The line, without a newline.
#[tracing::instrument(level = "trace", skip_all)]
fn format_bucket(summary: &BucketSummary) -> String {
    let row = &summary.row;
    let place = row.root.as_ref().map_or_else(
        || row.bucket.clone().unwrap_or_default(),
        |root| root.display().to_string(),
    );
    [
        row.name.to_string(),
        backend_str(row.backend).to_string(),
        place,
        download_str(row.download).to_string(),
        row.credential.clone(),
        format!("{} catalogs", summary.catalogs),
        format!(
            "stores: {}",
            if summary.stores.is_empty() {
                "-".to_string()
            } else {
                summary.stores.join(",")
            }
        ),
        format_timestamp(summary.created_at),
    ]
    .join("\t")
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::*;
    use crate::cli::{Cli, Command};
    use crate::db::test_db;

    /// Parses `okf-mcp buckets <args>`.
    fn command(args: &[&str]) -> BucketsCommand {
        let cli = Cli::try_parse_from(
            ["okf-mcp", "buckets"]
                .into_iter()
                .chain(args.iter().copied()),
        )
        .expect("the arguments parse");
        match cli.command {
            Some(Command::Buckets(command)) => command,
            other => panic!("not a buckets command: {other:?}"),
        }
    }

    #[tokio::test]
    async fn the_command_line_adds_lists_changes_and_removes_a_bucket() {
        let db = test_db().await;
        let dir = tempfile::tempdir().expect("a temporary directory");
        let root = dir.path().to_str().expect("UTF-8");
        let now = Utc::now();

        let added = buckets(
            &db.pool,
            command(&[
                "add",
                "archive",
                "--backend",
                "filesystem",
                "--root",
                root,
                "--download",
                "proxy",
            ]),
            now,
        )
        .await
        .expect("add");
        let listed = buckets(&db.pool, command(&["list"]), now)
            .await
            .expect("list");
        let set = buckets(
            &db.pool,
            command(&[
                "set",
                "archive",
                "--backend",
                "filesystem",
                "--root",
                root,
                "--download",
                "proxy",
                "--credential",
                "env:ARCHIVE",
            ]),
            now,
        )
        .await
        .expect("set");
        let shown = buckets(&db.pool, command(&["show", "archive"]), now)
            .await
            .expect("show");
        let removed = buckets(&db.pool, command(&["remove", "archive"]), now)
            .await
            .expect("remove");

        assert_eq!(added, "added bucket archive\n");
        assert!(listed.starts_with("archive\tfilesystem\t"), "{listed}");
        assert_eq!(set, "changed bucket archive\n");
        assert!(shown.contains("env:ARCHIVE"), "{shown}");
        assert_eq!(removed, "removed bucket archive\n");
    }

    #[tokio::test]
    async fn a_referenced_buckets_location_cannot_change_from_the_command_line() {
        let db = test_db().await;
        crate::db::main_in_the_account_database(&db.pool).await;
        let dir = tempfile::tempdir().expect("a temporary directory");
        let other = tempfile::tempdir().expect("a second directory");
        let now = Utc::now();
        let add = |root: &std::path::Path, verb: &'static str| {
            let root = root.to_str().expect("UTF-8").to_string();
            let pool = db.pool.clone();
            async move {
                buckets(
                    &pool,
                    command(&[
                        verb,
                        "archive",
                        "--backend",
                        "filesystem",
                        "--root",
                        &root,
                        "--download",
                        "proxy",
                    ]),
                    now,
                )
                .await
            }
        };
        add(dir.path(), "add").await.expect("add");
        set_store_bucket(
            &db.pool,
            &StoreName::main(),
            Some(&BucketName::new("archive").expect("a name")),
            now,
        )
        .await
        .expect("name it from the store");

        let refused = add(other.path(), "set")
            .await
            .expect_err("a location change");

        let text = refused.to_string();
        assert!(text.contains("root"), "{text}");
        assert!(
            !text.contains(other.path().to_str().expect("UTF-8")),
            "{text}"
        );
    }

    #[tokio::test]
    async fn set_bucket_names_and_clears_a_stores_bucket() {
        let db = test_db().await;
        crate::db::main_in_the_account_database(&db.pool).await;
        let dir = tempfile::tempdir().expect("a temporary directory");
        let now = Utc::now();
        buckets(
            &db.pool,
            command(&[
                "add",
                "archive",
                "--backend",
                "filesystem",
                "--root",
                dir.path().to_str().expect("UTF-8"),
                "--download",
                "proxy",
            ]),
            now,
        )
        .await
        .expect("add");
        let parse = |args: &[&str]| {
            let cli = Cli::try_parse_from(
                ["okf-mcp", "stores"]
                    .into_iter()
                    .chain(args.iter().copied()),
            )
            .expect("the arguments parse");
            match cli.command {
                Some(Command::Stores(crate::cli::StoresCommand::SetBucket {
                    store,
                    bucket,
                    ..
                })) => (store, bucket),
                other => panic!("not set-bucket: {other:?}"),
            }
        };

        let (store, bucket) = parse(&["set-bucket", "main", "archive"]);
        let named = set_store_bucket(&db.pool, &store, bucket.as_ref(), now)
            .await
            .expect("name");
        let (store, bucket) = parse(&["set-bucket", "main", "--none"]);
        let cleared = set_store_bucket(&db.pool, &store, bucket.as_ref(), now)
            .await
            .expect("clear");
        let again = set_store_bucket(&db.pool, &store, bucket.as_ref(), now)
            .await
            .expect("again");

        assert!(named.contains("bucket archive"), "{named}");
        assert!(cleared.contains("the default bucket"), "{cleared}");
        assert!(again.contains("already uses"), "{again}");
        assert!(Cli::try_parse_from(["okf-mcp", "stores", "set-bucket", "main"]).is_err());
        assert!(
            Cli::try_parse_from(["okf-mcp", "stores", "set-bucket", "main", "a", "--none"])
                .is_err()
        );
    }
}
