//! The `buckets` table (migration `0054_attachment_buckets.sql`): where each
//! attachment bucket's bytes live, read by [`crate::attachments::buckets::Buckets`]
//! and changed by the admin API and the command line (attachments plan, Task 6).
//!
//! A row holds a *reference* to a credential, never the credential itself, so a
//! row is safe to show an admin. Every change records its audit entry, sends
//! [`Invalidation::Bucket`] and commits in one account transaction.
//!
//! **Location is fixed once used (plan P7).** `backend`, `bucket`, `prefix` and
//! `root` cannot change while any catalog or store names the row: that would
//! silently move every catalog's bytes out from under its inventory. The other
//! fields reach the same bytes differently and may change.
//!
//! **Lock order** (`tools/agentic/lessons.md`): the users the entry resolves
//! ([`audit::lock_people`]), then the store row (`FOR NO KEY UPDATE`, only in
//! [`set_store_bucket`]), then the bucket row (`FOR UPDATE` to change or remove
//! it, `FOR SHARE` to name it), then the `server_state` row ([`invalidate`]).
//! A catalog's creation does not lock the store row: it reads `stores.bucket`
//! plainly ([`crate::stores::placement::bucket_for`]) and then takes the bucket
//! row `FOR SHARE` ([`lock_for_catalog`]). If the store was pointed elsewhere or
//! the bucket removed in between, the catalog still names a bucket that exists
//! (the share lock holds it) or is refused with "try again". Changing or
//! removing a bucket reads the stores and catalogs that name it without locking
//! them: a writer that names the bucket holds it `FOR SHARE` first, so the
//! change waits for that writer and then sees its row.

use chrono::{DateTime, Utc};
use sqlx::{PgConnection, PgExecutor, PgPool};
use url::Url;

use crate::attachments::buckets::{
    BucketBackend, BucketName, BucketRow, Buckets, DownloadMode, DEFAULT_BUCKET,
};
use crate::attachments::credentials::CredentialRef;
use crate::error::OkfError;
use crate::invalidate::{invalidate, Invalidation};
use crate::store::audit::{self, Action, AuditActor, Entry, People, Target};
use crate::store::decode_column;
use crate::stores::StoreName;

/// What every query selects of a row.
const COLUMNS: &str = "name, backend, bucket, region, endpoint, public_endpoint, \
                       force_path_style, root, download, prefix, credential";

/// The text of the refusal for the bucket the configuration owns.
const DEFAULT_IS_CONFIGURED: &str = "the default bucket is set by [attachments.default_bucket] in \
                                     the configuration file; change it there";

/// [`BucketRow`] as the query returns it: nullable text columns.
#[derive(sqlx::FromRow)]
struct BucketColumns {
    name: String,
    backend: String,
    bucket: Option<String>,
    region: Option<String>,
    endpoint: Option<String>,
    public_endpoint: Option<String>,
    force_path_style: bool,
    root: Option<String>,
    download: String,
    prefix: String,
    credential: String,
}

impl TryFrom<BucketColumns> for BucketRow {
    type Error = OkfError;

    /// Checks the columns the table's CHECKs already constrain, so a
    /// hand-edited row is an error instead of a guess.
    ///
    /// # Errors
    /// [`OkfError::Database`] (a `ColumnDecode`, naming the column) for a
    /// value the table would not have accepted.
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(uninstrumented_fn, reason = "maps a value, no I/O")
    )]
    fn try_from(columns: BucketColumns) -> Result<Self, Self::Error> {
        let backend = decode_column(
            match columns.backend.as_str() {
                "s3" => Some(BucketBackend::S3),
                "filesystem" => Some(BucketBackend::Filesystem),
                _ => None,
            },
            "buckets.backend",
        )?;
        let download = decode_column(
            match columns.download.as_str() {
                "presign" => Some(DownloadMode::Presign),
                "proxy" => Some(DownloadMode::Proxy),
                _ => None,
            },
            "buckets.download",
        )?;
        let url = |text: Option<String>, column: &'static str| {
            text.map(|text| decode_column(Url::parse(&text).ok(), column))
                .transpose()
        };
        Ok(Self {
            name: decode_column(BucketName::new(&columns.name).ok(), "buckets.name")?,
            backend,
            bucket: columns.bucket,
            region: columns.region,
            endpoint: url(columns.endpoint, "buckets.endpoint")?,
            public_endpoint: url(columns.public_endpoint, "buckets.public_endpoint")?,
            force_path_style: columns.force_path_style,
            root: columns.root.map(std::path::PathBuf::from),
            download,
            prefix: columns.prefix,
            credential: columns.credential,
        })
    }
}

/// The backend as the table spells it.
///
/// # Arguments
/// * `backend` - the backend.
///
/// # Returns
/// `"s3"` or `"filesystem"`.
#[cfg_attr(
    dylint_lib = "hyp_tracing",
    allow(uninstrumented_fn, reason = "a pure match over the variants")
)]
pub const fn backend_str(backend: BucketBackend) -> &'static str {
    match backend {
        BucketBackend::S3 => "s3",
        BucketBackend::Filesystem => "filesystem",
    }
}

/// The download mode as the table spells it.
///
/// # Arguments
/// * `mode` - the mode.
///
/// # Returns
/// `"presign"` or `"proxy"`.
#[cfg_attr(
    dylint_lib = "hyp_tracing",
    allow(uninstrumented_fn, reason = "a pure match over the variants")
)]
pub const fn download_str(mode: DownloadMode) -> &'static str {
    match mode {
        DownloadMode::Presign => "presign",
        DownloadMode::Proxy => "proxy",
    }
}

/// One bucket as the admin surface lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BucketSummary {
    /// The row.
    pub row: BucketRow,
    /// When it was added (server clock).
    pub created_at: DateTime<Utc>,
    /// When it last changed.
    pub updated_at: DateTime<Utc>,
    /// How many catalogs name it, counting every row (a deleted catalog keeps
    /// its bytes until its cleanup has run).
    pub catalogs: i64,
    /// The stores that name it, sorted.
    pub stores: Vec<String>,
}

/// [`BucketSummary`] as the query returns it.
#[derive(sqlx::FromRow)]
struct SummaryColumns {
    #[sqlx(flatten)]
    row: BucketColumns,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
    catalogs: i64,
    stores: Vec<String>,
}

impl TryFrom<SummaryColumns> for BucketSummary {
    type Error = OkfError;

    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(uninstrumented_fn, reason = "maps a value, no I/O")
    )]
    fn try_from(columns: SummaryColumns) -> Result<Self, Self::Error> {
        Ok(Self {
            row: BucketRow::try_from(columns.row)?,
            created_at: columns.created_at,
            updated_at: columns.updated_at,
            catalogs: columns.catalogs,
            stores: columns.stores,
        })
    }
}

/// The row of the bucket called `name`.
///
/// # Arguments
/// * `executor` - the account database.
/// * `name` - the bucket's name.
///
/// # Returns
/// Its row, or `None` if there is no such bucket.
///
/// # Errors
/// [`OkfError::Database`], or a `ColumnDecode` for a hand-edited row.
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "buckets.by_name"))]
pub async fn by_name<'e>(
    executor: impl PgExecutor<'e>,
    name: &BucketName,
) -> Result<Option<BucketRow>, OkfError> {
    sqlx::query_as::<_, BucketColumns>(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM buckets WHERE name = $1"
    )))
    .bind(name.as_str())
    .fetch_optional(executor)
    .await?
    .map(BucketRow::try_from)
    .transpose()
}

/// Every bucket, or the one called `only`, with what names it.
///
/// # Arguments
/// * `executor` - the account database.
/// * `only` - one bucket's name, or `None` for all.
///
/// # Returns
/// The summaries in name order.
///
/// # Errors
/// [`OkfError::Database`], or a `ColumnDecode` for a hand-edited row.
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "buckets.summaries"))]
async fn summaries_where<'e>(
    executor: impl PgExecutor<'e>,
    only: Option<&BucketName>,
) -> Result<Vec<BucketSummary>, OkfError> {
    sqlx::query_as::<_, SummaryColumns>(
        "SELECT b.name, b.backend, b.bucket, b.region, b.endpoint, b.public_endpoint, \
                b.force_path_style, b.root, b.download, b.prefix, b.credential, \
                b.created_at, b.updated_at, \
                (SELECT count(*) FROM catalogs c WHERE c.bucket = b.name) AS catalogs, \
                COALESCE((SELECT array_agg(s.name ORDER BY s.name) FROM stores s \
                          WHERE s.bucket = b.name), '{}') AS stores \
         FROM buckets b WHERE ($1::text IS NULL OR b.name = $1) ORDER BY b.name",
    )
    .bind(only.map(BucketName::as_str))
    .fetch_all(executor)
    .await?
    .into_iter()
    .map(BucketSummary::try_from)
    .collect()
}

/// Every bucket, in name order.
///
/// # Arguments
/// * `executor` - the account database.
///
/// # Returns
/// The summaries.
///
/// # Errors
/// [`OkfError::Database`], or a `ColumnDecode` for a hand-edited row.
#[tracing::instrument(level = "debug", skip_all)]
pub async fn summaries(executor: &PgPool) -> Result<Vec<BucketSummary>, OkfError> {
    summaries_where(executor, None).await
}

/// The bucket called `name`, with what names it.
///
/// # Arguments
/// * `executor` - the account database.
/// * `name` - the bucket's name.
///
/// # Returns
/// The summary.
///
/// # Errors
/// [`OkfError::UnknownName`] for no such bucket; [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all)]
pub async fn summary(executor: &PgPool, name: &BucketName) -> Result<BucketSummary, OkfError> {
    summaries_where(executor, Some(name))
        .await?
        .into_iter()
        .next()
        .ok_or_else(|| unknown_bucket(name.as_str()))
}

/// The refusal for a bucket with no row.
///
/// # Arguments
/// * `name` - what was asked for.
///
/// # Returns
/// [`OkfError::UnknownName`].
#[cfg_attr(
    dylint_lib = "hyp_tracing",
    allow(uninstrumented_fn, reason = "builds an error value")
)]
pub fn unknown_bucket(name: &str) -> OkfError {
    OkfError::UnknownName {
        noun: "bucket",
        name: name.to_string(),
    }
}

/// Refuses a row an admin may not store: a broken shape, a malformed
/// credential reference, a relative filesystem root, or the configured bucket.
///
/// The messages never echo the credential reference, only say it is malformed.
///
/// # Arguments
/// * `row` - the proposed row.
///
/// # Errors
/// [`OkfError::Refused`] naming the broken rule.
#[tracing::instrument(level = "debug", skip_all)]
fn check_admin_row(row: &BucketRow) -> Result<(), OkfError> {
    if row.name.as_str() == DEFAULT_BUCKET {
        return Err(OkfError::Refused {
            reason: DEFAULT_IS_CONFIGURED.to_string(),
        });
    }
    row.validate()?;
    // Refused at write time, not at first use: a bad reference would otherwise
    // be found when the first upload fails.
    CredentialRef::parse(&row.credential).map_err(|error| OkfError::Refused {
        reason: error.to_string(),
    })?;
    if let Some(root) = &row.root {
        let plain = root.is_absolute()
            && root
                .components()
                .all(|part| !matches!(part, std::path::Component::ParentDir));
        if !plain || root.to_str().is_none() {
            return Err(OkfError::Refused {
                reason: "a filesystem bucket's root is an absolute path without `..` (UTF-8)"
                    .to_string(),
            });
        }
    }
    Ok(())
}

/// Adds a bucket, after checking that it can be reached.
///
/// The check (`Buckets::probe`) runs before the transaction, so no lock is held
/// during a network call.
///
/// # Arguments
/// * `pool` - the account database.
/// * `buckets` - the registry, whose client build runs the check.
/// * `row` - the bucket to add (never `default`).
/// * `actor` - who, for the audit log.
/// * `now` - the server clock.
///
/// # Returns
/// The new bucket.
///
/// # Errors
/// [`OkfError::Refused`] for a malformed row or credential reference, the name
/// `default`, a name already used, or a bucket that cannot be reached (the
/// reply names no host, path or credential); [`OkfError::Database`], a failed
/// audit write included.
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "buckets.add"))]
pub async fn add(
    pool: &PgPool,
    buckets: &Buckets,
    row: BucketRow,
    actor: &AuditActor,
    now: DateTime<Utc>,
) -> Result<BucketSummary, OkfError> {
    check_admin_row(&row)?;
    buckets.probe(&row).await?;
    let mut tx = pool.begin().await?;
    audit::lock_people(&mut tx, actor, &People::default()).await?;
    insert(&mut tx, &row, now).await?;
    record(
        &mut tx,
        actor,
        Action::BucketAdded,
        &row.name,
        serde_json::json!({
            "backend": backend_str(row.backend),
            "download": download_str(row.download),
        }),
        now,
    )
    .await?;
    invalidate(&mut *tx, &[Invalidation::bucket(&row.name)]).await?;
    tx.commit().await?;
    summary(pool, &row.name).await
}

/// Writes a new row. A taken name is a refusal.
///
/// # Errors
/// [`OkfError::Refused`] for a name already used; [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "buckets.insert"))]
async fn insert(
    conn: &mut PgConnection,
    row: &BucketRow,
    now: DateTime<Utc>,
) -> Result<(), OkfError> {
    let inserted = bind_row(
        sqlx::query(
            "INSERT INTO buckets (name, backend, bucket, region, endpoint, public_endpoint, \
                                  force_path_style, root, download, prefix, credential, \
                                  created_at, updated_at) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $12)",
        ),
        row,
    )?
    .bind(now)
    .execute(&mut *conn)
    .await;
    match inserted {
        Ok(_) => Ok(()),
        Err(error)
            if error.as_database_error().and_then(|db| db.constraint()) == Some("buckets_pkey") =>
        {
            Err(OkfError::Refused {
                reason: format!("bucket {} already exists", row.name),
            })
        }
        Err(error) => Err(error.into()),
    }
}

/// Binds the eleven columns of `row`, `$1` to `$11`, to a statement.
///
/// # Errors
/// [`OkfError::Refused`] for a filesystem root that is not UTF-8 (the table
/// holds text).
#[cfg_attr(
    dylint_lib = "hyp_tracing",
    allow(uninstrumented_fn, reason = "binds values, no I/O")
)]
fn bind_row<'q>(
    query: sqlx::query::Query<'q, sqlx::Postgres, sqlx::postgres::PgArguments>,
    row: &'q BucketRow,
) -> Result<sqlx::query::Query<'q, sqlx::Postgres, sqlx::postgres::PgArguments>, OkfError> {
    let root = row
        .root
        .as_deref()
        .map(|root| {
            root.to_str().ok_or_else(|| OkfError::Refused {
                reason: "a filesystem bucket's root must be UTF-8 text".to_string(),
            })
        })
        .transpose()?;
    Ok(query
        .bind(row.name.as_str())
        .bind(backend_str(row.backend))
        .bind(row.bucket.as_deref())
        .bind(row.region.as_deref())
        .bind(row.endpoint.as_ref().map(Url::as_str))
        .bind(row.public_endpoint.as_ref().map(Url::as_str))
        .bind(row.force_path_style)
        .bind(root)
        .bind(download_str(row.download))
        .bind(row.prefix.as_str())
        .bind(row.credential.as_str()))
}

/// Records a bucket entry.
///
/// # Errors
/// [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all)]
async fn record(
    conn: &mut PgConnection,
    actor: &AuditActor,
    action: Action,
    name: &BucketName,
    details: serde_json::Value,
    now: DateTime<Utc>,
) -> Result<(), OkfError> {
    audit::record(
        conn,
        actor,
        &Entry {
            action,
            target: Target::Bucket(name.as_str()),
            person: None,
            teams: &[],
            details,
        },
        now,
    )
    .await?;
    Ok(())
}

/// The fields of the location (plan P7): the ones that cannot change while a
/// catalog or store names the bucket.
///
/// # Arguments
/// * `old` - the stored row.
/// * `new` - the proposed row.
///
/// # Returns
/// The names of the location fields that differ.
#[cfg_attr(
    dylint_lib = "hyp_tracing",
    allow(uninstrumented_fn, reason = "a pure comparison")
)]
pub fn location_changes(old: &BucketRow, new: &BucketRow) -> Vec<&'static str> {
    [
        ("backend", old.backend != new.backend),
        ("bucket", old.bucket != new.bucket),
        ("prefix", old.prefix != new.prefix),
        ("root", old.root != new.root),
    ]
    .into_iter()
    .filter_map(|(field, differs)| differs.then_some(field))
    .collect()
}

/// Every field of a row that differs, by name (never a value).
///
/// # Arguments
/// * `old` - the stored row.
/// * `new` - the proposed row.
///
/// # Returns
/// The names of the fields that differ.
#[cfg_attr(
    dylint_lib = "hyp_tracing",
    allow(uninstrumented_fn, reason = "a pure comparison")
)]
fn changed_fields(old: &BucketRow, new: &BucketRow) -> Vec<&'static str> {
    [
        ("backend", old.backend != new.backend),
        ("bucket", old.bucket != new.bucket),
        ("region", old.region != new.region),
        ("endpoint", old.endpoint != new.endpoint),
        (
            "public_endpoint",
            old.public_endpoint != new.public_endpoint,
        ),
        (
            "force_path_style",
            old.force_path_style != new.force_path_style,
        ),
        ("root", old.root != new.root),
        ("download", old.download != new.download),
        ("prefix", old.prefix != new.prefix),
        ("credential", old.credential != new.credential),
    ]
    .into_iter()
    .filter_map(|(field, differs)| differs.then_some(field))
    .collect()
}

/// Whether a catalog or a store names the bucket, and how many of each.
///
/// # Arguments
/// * `conn` - the account database; the caller holds the bucket's row lock.
/// * `name` - the bucket.
///
/// # Returns
/// `(catalogs, stores)`.
///
/// # Errors
/// [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "buckets.references"))]
async fn references<'e>(
    executor: impl PgExecutor<'e>,
    name: &BucketName,
) -> Result<(i64, i64), OkfError> {
    Ok(sqlx::query_as(
        "SELECT (SELECT count(*) FROM catalogs WHERE bucket = $1), \
                (SELECT count(*) FROM stores WHERE bucket = $1)",
    )
    .bind(name.as_str())
    .fetch_one(executor)
    .await?)
}

/// The text of the refusal for a bucket something still names.
///
/// # Arguments
/// * `name` - the bucket.
/// * `catalogs` - how many catalogs name it.
/// * `stores` - how many stores name it.
///
/// # Returns
/// The sentence.
#[cfg_attr(
    dylint_lib = "hyp_tracing",
    allow(uninstrumented_fn, reason = "formats a string")
)]
fn in_use(name: &BucketName, catalogs: i64, stores: i64) -> String {
    format!("bucket {name} is named by {catalogs} catalog(s) and {stores} store(s)")
}

/// Replaces a bucket's settings (`PUT`). A change to the location (`backend`,
/// `bucket`, `prefix`, `root`) is refused while a catalog or store names the
/// bucket. The same settings again are no change: nothing is written or recorded.
///
/// Order: the unchanged and location checks run first, without locks; then the
/// reachability check, outside any transaction, on the proposed row; then both
/// checks again under the bucket's row lock.
///
/// # Arguments
/// * `pool` - the account database.
/// * `buckets` - the registry, whose client build runs the check.
/// * `row` - the new settings, named for an existing bucket (never `default`).
/// * `actor` - who, for the audit log.
/// * `now` - the server clock.
///
/// # Returns
/// The bucket as it is now, and whether anything changed.
///
/// # Errors
/// [`OkfError::UnknownName`] for no such bucket; [`OkfError::Refused`] for a
/// malformed row, a location change to a bucket in use (naming the fields), or a
/// bucket that cannot be reached; [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "buckets.replace"))]
pub async fn replace(
    pool: &PgPool,
    buckets: &Buckets,
    row: BucketRow,
    actor: &AuditActor,
    now: DateTime<Utc>,
) -> Result<(BucketSummary, bool), OkfError> {
    check_admin_row(&row)?;
    // First, without locks: no such bucket, nothing to change, or a location
    // change to a bucket in use are answered before any network call, so an
    // unchanged `PUT` never probes and a refused one never touches the new
    // location.
    let seen = by_name(pool, &row.name)
        .await?
        .ok_or_else(|| unknown_bucket(row.name.as_str()))?;
    if changed_fields(&seen, &row).is_empty() {
        return Ok((summary(pool, &row.name).await?, false));
    }
    refuse_location_change(pool, &seen, &row).await?;
    buckets.probe(&row).await?;
    let mut tx = pool.begin().await?;
    audit::lock_people(&mut tx, actor, &People::default()).await?;
    // Again under the row lock: the bucket may have changed, or been named,
    // since the first look.
    let old = lock_row(&mut tx, &row.name).await?;
    let fields = changed_fields(&old, &row);
    if fields.is_empty() {
        drop(tx);
        return Ok((summary(pool, &row.name).await?, false));
    }
    refuse_location_change(&mut *tx, &old, &row).await?;
    bind_row(
        sqlx::query(
            "UPDATE buckets SET backend = $2, bucket = $3, region = $4, endpoint = $5, \
                 public_endpoint = $6, force_path_style = $7, root = $8, download = $9, \
                 prefix = $10, credential = $11, updated_at = $12 WHERE name = $1",
        ),
        &row,
    )?
    .bind(now)
    .execute(&mut *tx)
    .await?;
    record(
        &mut tx,
        actor,
        Action::BucketChanged,
        &row.name,
        serde_json::json!({ "fields": fields }),
        now,
    )
    .await?;
    invalidate(&mut *tx, &[Invalidation::bucket(&row.name)]).await?;
    tx.commit().await?;
    Ok((summary(pool, &row.name).await?, true))
}

/// Refuses a change to the location of a bucket that a catalog or store names
/// (plan P7), naming the fields.
///
/// # Arguments
/// * `executor` - the account database (a transaction holding the bucket's row
///   lock, or the pool for the first, unlocked look).
/// * `old` - the stored row.
/// * `new` - the proposed row.
///
/// # Errors
/// [`OkfError::Refused`] naming the location fields that differ; [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all)]
async fn refuse_location_change<'e>(
    executor: impl PgExecutor<'e>,
    old: &BucketRow,
    new: &BucketRow,
) -> Result<(), OkfError> {
    let location = location_changes(old, new);
    if location.is_empty() {
        return Ok(());
    }
    let (catalogs, stores) = references(executor, &new.name).await?;
    if catalogs + stores > 0 {
        return Err(OkfError::Refused {
            reason: format!(
                "{}; its location ({}) cannot change while it is in use",
                in_use(&new.name, catalogs, stores),
                location.join(", ")
            ),
        });
    }
    Ok(())
}

/// Reads a bucket's row and locks it `FOR UPDATE`.
///
/// # Errors
/// [`OkfError::UnknownName`] for no such bucket; [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "buckets.lock_row"))]
async fn lock_row(conn: &mut PgConnection, name: &BucketName) -> Result<BucketRow, OkfError> {
    sqlx::query_as::<_, BucketColumns>(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM buckets WHERE name = $1 FOR UPDATE"
    )))
    .bind(name.as_str())
    .fetch_optional(conn)
    .await?
    .map(BucketRow::try_from)
    .transpose()?
    .ok_or_else(|| unknown_bucket(name.as_str()))
}

/// Removes a bucket that nothing names. Never `default`.
///
/// # Arguments
/// * `pool` - the account database.
/// * `name` - the bucket.
/// * `actor` - who, for the audit log.
/// * `now` - the server clock.
///
/// # Errors
/// [`OkfError::UnknownName`] for no such bucket; [`OkfError::Refused`] for
/// `default` or a bucket a catalog or store names; [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "buckets.remove"))]
pub async fn remove(
    pool: &PgPool,
    name: &BucketName,
    actor: &AuditActor,
    now: DateTime<Utc>,
) -> Result<(), OkfError> {
    if name.as_str() == DEFAULT_BUCKET {
        return Err(OkfError::Refused {
            reason: "the default bucket cannot be removed".to_string(),
        });
    }
    let mut tx = pool.begin().await?;
    audit::lock_people(&mut tx, actor, &People::default()).await?;
    lock_row(&mut tx, name).await?;
    let (catalogs, stores) = references(&mut *tx, name).await?;
    if catalogs + stores > 0 {
        return Err(OkfError::Refused {
            reason: format!("{}; it cannot be removed", in_use(name, catalogs, stores)),
        });
    }
    sqlx::query("DELETE FROM buckets WHERE name = $1")
        .bind(name.as_str())
        .execute(&mut *tx)
        .await?;
    record(
        &mut tx,
        actor,
        Action::BucketRemoved,
        name,
        serde_json::json!({}),
        now,
    )
    .await?;
    invalidate(&mut *tx, &[Invalidation::bucket(name)]).await?;
    tx.commit().await?;
    Ok(())
}

/// Sets the bucket new catalogs on a store use (`Some`), or clears it (`None`,
/// so `default` applies). Catalogs that exist keep their bucket (it is recorded
/// on the catalog when it is created). The same value again is no change:
/// nothing is written or recorded.
///
/// # Arguments
/// * `pool` - the account database.
/// * `store` - the store.
/// * `bucket` - the bucket, or `None`.
/// * `actor` - who, for the audit log.
/// * `now` - the server clock.
///
/// # Returns
/// `true` if the store's bucket changed.
///
/// # Errors
/// [`OkfError::UnknownName`] for an unknown store or bucket;
/// [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "buckets.set_store_bucket"))]
pub async fn set_store_bucket(
    pool: &PgPool,
    store: &StoreName,
    bucket: Option<&BucketName>,
    actor: &AuditActor,
    now: DateTime<Utc>,
) -> Result<bool, OkfError> {
    let mut tx = pool.begin().await?;
    audit::lock_people(&mut tx, actor, &People::default()).await?;
    let previous: Option<Option<String>> =
        sqlx::query_scalar("SELECT bucket FROM stores WHERE name = $1 FOR NO KEY UPDATE")
            .bind(store.as_str())
            .fetch_optional(&mut *tx)
            .await?;
    let previous = previous.ok_or_else(|| OkfError::UnknownName {
        noun: "store",
        name: store.to_string(),
    })?;
    if previous.as_deref() == bucket.map(BucketName::as_str) {
        return Ok(false);
    }
    if let Some(bucket) = bucket {
        let found: Option<i32> =
            sqlx::query_scalar("SELECT 1 FROM buckets WHERE name = $1 FOR SHARE")
                .bind(bucket.as_str())
                .fetch_optional(&mut *tx)
                .await?;
        found.ok_or_else(|| unknown_bucket(bucket.as_str()))?;
    }
    sqlx::query("UPDATE stores SET bucket = $2 WHERE name = $1")
        .bind(store.as_str())
        .bind(bucket.map(BucketName::as_str))
        .execute(&mut *tx)
        .await?;
    audit::record(
        &mut tx,
        actor,
        &Entry {
            action: Action::StoreBucketChanged,
            target: Target::Store(store.as_str()),
            person: None,
            teams: &[],
            details: serde_json::json!({
                "from": previous,
                "to": bucket.map(BucketName::as_str),
            }),
        },
        now,
    )
    .await?;
    tx.commit().await?;
    Ok(true)
}

/// Locks the row of the bucket a new catalog names `FOR SHARE`, so the bucket
/// cannot be removed, or its location changed, before the catalog's row is
/// committed.
///
/// `default` may have no row: it is seeded at start-up, and only when
/// attachments are enabled.
///
/// # Arguments
/// * `conn` - the creating transaction's connection.
/// * `bucket` - the bucket the catalog will name.
///
/// # Errors
/// [`OkfError::Refused`] for a non-default bucket with no row (it was removed
/// since the store named it; try again); [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "buckets.lock_for_catalog"))]
pub async fn lock_for_catalog(
    conn: &mut PgConnection,
    bucket: &BucketName,
) -> Result<(), OkfError> {
    let found: Option<i32> = sqlx::query_scalar("SELECT 1 FROM buckets WHERE name = $1 FOR SHARE")
        .bind(bucket.as_str())
        .fetch_optional(conn)
        .await?;
    if found.is_none() && bucket.as_str() != DEFAULT_BUCKET {
        return Err(OkfError::Refused {
            reason: format!(
                "bucket {bucket} was removed while the catalog was being created; try again"
            ),
        });
    }
    Ok(())
}

/// Makes the `default` row equal to the configured one, at start-up with
/// attachments enabled: inserts it, or updates the fields that may change. A
/// location change to a `default` a catalog or store names is refused (P7).
///
/// Idempotent across replicas: the second to start finds the row equal and
/// writes nothing.
///
/// # Arguments
/// * `pool` - the account database.
/// * `row` - `[attachments.default_bucket]`, named `default`.
/// * `now` - the server clock.
///
/// # Errors
/// [`OkfError::Refused`] naming the location fields that differ, when the
/// bucket is in use; [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "buckets.seed_default"))]
pub async fn seed_default(
    pool: &PgPool,
    row: &BucketRow,
    now: DateTime<Utc>,
) -> Result<(), OkfError> {
    let actor = AuditActor::system("startup");
    let mut tx = pool.begin().await?;
    audit::lock_people(&mut tx, &actor, &People::default()).await?;
    // Replicas that start together take turns, so the second finds the first's
    // row instead of failing on a duplicate insert.
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('okf.bucket-seed', 0))")
        .execute(&mut *tx)
        .await?;
    let existing = sqlx::query_as::<_, BucketColumns>(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM buckets WHERE name = $1 FOR UPDATE"
    )))
    .bind(row.name.as_str())
    .fetch_optional(&mut *tx)
    .await?
    .map(BucketRow::try_from)
    .transpose()?;
    let Some(old) = existing else {
        insert(&mut tx, row, now).await?;
        record(
            &mut tx,
            &actor,
            Action::BucketAdded,
            &row.name,
            serde_json::json!({
                "backend": backend_str(row.backend),
                "download": download_str(row.download),
                "source": "configuration",
            }),
            now,
        )
        .await?;
        invalidate(&mut *tx, &[Invalidation::bucket(&row.name)]).await?;
        tx.commit().await?;
        return Ok(());
    };
    let fields = changed_fields(&old, row);
    if fields.is_empty() {
        return Ok(());
    }
    let location = location_changes(&old, row);
    if !location.is_empty() {
        let (catalogs, stores) = references(&mut *tx, &row.name).await?;
        if catalogs + stores > 0 {
            return Err(OkfError::Refused {
                reason: format!(
                    "[attachments.default_bucket] changes the location of the default bucket \
                     ({}) while {} catalog(s) and {} store(s) use it; restore the old values, \
                     or move the data and the rows by hand first",
                    location.join(", "),
                    catalogs,
                    stores
                ),
            });
        }
    }
    bind_row(
        sqlx::query(
            "UPDATE buckets SET backend = $2, bucket = $3, region = $4, endpoint = $5, \
                 public_endpoint = $6, force_path_style = $7, root = $8, download = $9, \
                 prefix = $10, credential = $11, updated_at = $12 WHERE name = $1",
        ),
        row,
    )?
    .bind(now)
    .execute(&mut *tx)
    .await?;
    record(
        &mut tx,
        &actor,
        Action::BucketChanged,
        &row.name,
        serde_json::json!({ "fields": fields, "source": "configuration" }),
        now,
    )
    .await?;
    invalidate(&mut *tx, &[Invalidation::bucket(&row.name)]).await?;
    tx.commit().await?;
    Ok(())
}

/// The buckets some catalog names that have no row, in name order: what
/// start-up refuses to serve with (attachments enabled).
///
/// # Arguments
/// * `executor` - the account database.
///
/// # Returns
/// The missing names.
///
/// # Errors
/// [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "buckets.missing_for_catalogs"))]
pub async fn missing_for_catalogs<'e>(
    executor: impl PgExecutor<'e>,
) -> Result<Vec<String>, OkfError> {
    Ok(sqlx::query_scalar(
        "SELECT DISTINCT c.bucket FROM catalogs c \
         WHERE NOT EXISTS (SELECT 1 FROM buckets b WHERE b.name = c.bucket) ORDER BY 1",
    )
    .fetch_all(executor)
    .await?)
}

/// Fixtures the bucket tests of this module, the API and the command line
/// share.
#[cfg(test)]
pub(crate) mod testing {
    use std::path::Path;
    use std::sync::Arc;

    use super::*;
    use crate::attachments::credentials::AwsAccess;
    use crate::store::catalogs::{self, NewCatalog};

    /// A filesystem bucket called `name` rooted at `root`.
    pub(crate) fn fs_row(name: &str, root: &Path) -> BucketRow {
        BucketRow {
            name: BucketName::new(name).expect("a valid bucket name"),
            backend: BucketBackend::Filesystem,
            bucket: None,
            region: None,
            endpoint: None,
            public_endpoint: None,
            force_path_style: false,
            root: Some(root.to_path_buf()),
            download: DownloadMode::Proxy,
            prefix: String::new(),
            credential: "default-chain".to_string(),
        }
    }

    /// A registry over `pool` that reads no environment variable.
    pub(crate) fn registry(pool: &PgPool) -> Buckets {
        Buckets::new(pool.clone(), AwsAccess::aws(Arc::new(|_| None)))
    }

    /// A bucket's name.
    pub(crate) fn name(text: &str) -> BucketName {
        BucketName::new(text).expect("a valid bucket name")
    }

    /// Creates catalog `name` on the default store.
    pub(crate) async fn create_catalog(pool: &PgPool, catalog: &str) {
        let new = NewCatalog {
            name: catalog,
            display_name: &crate::labels::DisplayName::default(),
            description: "",
            owner_team: crate::db::TEST_TEAM,
        };
        catalogs::create(pool, &new, &AuditActor::cli(), Utc::now())
            .await
            .expect("create the catalog");
    }

    /// The bucket a catalog row names.
    pub(crate) async fn catalog_bucket(pool: &PgPool, catalog: &str) -> String {
        sqlx::query_scalar("SELECT bucket FROM catalogs WHERE name = $1")
            .bind(catalog)
            .fetch_one(pool)
            .await
            .expect("read the catalog's bucket")
    }
}

#[cfg(test)]
mod tests {
    use super::testing::{catalog_bucket, create_catalog, fs_row, name, registry};
    use super::*;
    use crate::db::test_db;
    use crate::store::audit::testing::entries;

    /// A database with the `main` store in it and one filesystem bucket
    /// called `archive`, plus the directory it lives in.
    async fn with_archive() -> (crate::db::pg_support::TestDb, tempfile::TempDir, Buckets) {
        let db = test_db().await;
        crate::db::main_in_the_account_database(&db.pool).await;
        let dir = tempfile::tempdir().expect("a temporary directory");
        let buckets = registry(&db.pool);
        add(
            &db.pool,
            &buckets,
            fs_row("archive", dir.path()),
            &AuditActor::cli(),
            Utc::now(),
        )
        .await
        .expect("add the bucket");
        (db, dir, buckets)
    }

    #[tokio::test]
    async fn a_store_without_a_bucket_uses_default() {
        let db = test_db().await;
        crate::db::main_in_the_account_database(&db.pool).await;

        create_catalog(&db.pool, "plain").await;

        assert_eq!(catalog_bucket(&db.pool, "plain").await, "default");
        let mut conn = db.pool.acquire().await.expect("a connection");
        let chosen = crate::stores::placement::bucket_for(&mut conn, &StoreName::main())
            .await
            .expect("the placement");
        assert_eq!(chosen.as_str(), "default");
    }

    #[tokio::test]
    async fn a_new_catalog_gets_its_stores_bucket() {
        let (db, _dir, _buckets) = with_archive().await;
        set_store_bucket(
            &db.pool,
            &StoreName::main(),
            Some(&name("archive")),
            &AuditActor::cli(),
            Utc::now(),
        )
        .await
        .expect("set the store's bucket");

        create_catalog(&db.pool, "kept").await;

        assert_eq!(catalog_bucket(&db.pool, "kept").await, "archive");
    }

    #[tokio::test]
    async fn changing_a_stores_bucket_affects_only_new_catalogs() {
        let (db, _dir, _buckets) = with_archive().await;
        let actor = AuditActor::cli();
        create_catalog(&db.pool, "before").await;
        let changed = set_store_bucket(
            &db.pool,
            &StoreName::main(),
            Some(&name("archive")),
            &actor,
            Utc::now(),
        )
        .await
        .expect("set the bucket");
        assert!(changed);
        create_catalog(&db.pool, "during").await;
        let cleared = set_store_bucket(&db.pool, &StoreName::main(), None, &actor, Utc::now())
            .await
            .expect("clear the bucket");
        assert!(cleared);
        create_catalog(&db.pool, "after").await;

        assert_eq!(catalog_bucket(&db.pool, "before").await, "default");
        assert_eq!(catalog_bucket(&db.pool, "during").await, "archive");
        assert_eq!(catalog_bucket(&db.pool, "after").await, "default");
        let again = set_store_bucket(&db.pool, &StoreName::main(), None, &actor, Utc::now())
            .await
            .expect("clear it again");
        assert!(!again, "the same value is no change");
    }

    #[tokio::test]
    async fn setting_a_store_to_an_unknown_bucket_or_store_is_refused() {
        let (db, _dir, _buckets) = with_archive().await;
        let actor = AuditActor::cli();

        let bucket = set_store_bucket(
            &db.pool,
            &StoreName::main(),
            Some(&name("nowhere")),
            &actor,
            Utc::now(),
        )
        .await;
        let store = set_store_bucket(
            &db.pool,
            &StoreName::parse("no-such-store").expect("a name"),
            Some(&name("archive")),
            &actor,
            Utc::now(),
        )
        .await;

        assert!(matches!(
            bucket,
            Err(OkfError::UnknownName { noun: "bucket", .. })
        ));
        assert!(matches!(
            store,
            Err(OkfError::UnknownName { noun: "store", .. })
        ));
    }

    #[tokio::test]
    async fn adding_an_unreachable_bucket_is_refused() {
        let db = test_db().await;
        let dir = tempfile::tempdir().expect("a temporary directory");
        let missing = dir.path().join("not-there").join("deeper");

        let refused = add(
            &db.pool,
            &registry(&db.pool),
            fs_row("lost", &missing),
            &AuditActor::cli(),
            Utc::now(),
        )
        .await
        .expect_err("a directory that does not exist");

        let OkfError::Refused { reason } = refused else {
            panic!("not a refusal: {refused:?}");
        };
        assert!(reason.contains("cannot be reached"), "{reason}");
        assert!(
            !reason.contains(dir.path().to_str().expect("UTF-8")),
            "the path leaked: {reason}"
        );
        assert!(by_name(&db.pool, &name("lost"))
            .await
            .expect("read")
            .is_none());
        assert!(entries(&db.pool, "bucket.added").await.is_empty());
    }

    #[tokio::test]
    async fn a_bad_credential_reference_or_root_is_refused_at_write_time() {
        let db = test_db().await;
        let dir = tempfile::tempdir().expect("a temporary directory");
        let buckets = registry(&db.pool);
        let mut bad_credential = fs_row("one", dir.path());
        bad_credential.credential = "env:".to_string();
        let mut relative = fs_row("two", dir.path());
        relative.root = Some("relative/dir".into());
        let mut climbing = fs_row("three", dir.path());
        climbing.root = Some(dir.path().join("..").join("x"));
        let configured = fs_row("default", dir.path());

        for row in [bad_credential, relative, climbing, configured] {
            let refused = add(&db.pool, &buckets, row, &AuditActor::cli(), Utc::now()).await;
            assert!(
                matches!(refused, Err(OkfError::Refused { .. })),
                "{refused:?}"
            );
        }
    }

    #[tokio::test]
    async fn adding_a_bucket_twice_is_refused() {
        let (db, dir, buckets) = with_archive().await;

        let twice = add(
            &db.pool,
            &buckets,
            fs_row("archive", dir.path()),
            &AuditActor::cli(),
            Utc::now(),
        )
        .await;

        assert!(matches!(twice, Err(OkfError::Refused { .. })), "{twice:?}");
    }

    #[tokio::test]
    async fn a_referenced_bucket_cannot_be_removed() {
        let (db, _dir, _buckets) = with_archive().await;
        let actor = AuditActor::cli();
        set_store_bucket(
            &db.pool,
            &StoreName::main(),
            Some(&name("archive")),
            &actor,
            Utc::now(),
        )
        .await
        .expect("name it from the store");

        let by_store = remove(&db.pool, &name("archive"), &actor, Utc::now()).await;
        set_store_bucket(&db.pool, &StoreName::main(), None, &actor, Utc::now())
            .await
            .expect("clear the store");
        sqlx::query("INSERT INTO catalogs (name, description, created_at, bucket) VALUES ('c', '', now(), 'archive')")
            .execute(&db.pool)
            .await
            .expect("a catalog that names the bucket");
        let by_catalog = remove(&db.pool, &name("archive"), &actor, Utc::now()).await;
        let default = remove(&db.pool, &name("default"), &actor, Utc::now()).await;

        for refused in [by_store, by_catalog, default] {
            assert!(
                matches!(refused, Err(OkfError::Refused { .. })),
                "{refused:?}"
            );
        }
        assert!(by_name(&db.pool, &name("archive"))
            .await
            .expect("read")
            .is_some());
        sqlx::query("DELETE FROM catalogs WHERE name = 'c'")
            .execute(&db.pool)
            .await
            .expect("drop the catalog");
        remove(&db.pool, &name("archive"), &actor, Utc::now())
            .await
            .expect("an unused bucket is removed");
        assert!(by_name(&db.pool, &name("archive"))
            .await
            .expect("read")
            .is_none());
    }

    #[tokio::test]
    async fn a_referenced_buckets_location_cannot_change() {
        let (db, dir, buckets) = with_archive().await;
        create_catalog(&db.pool, "kept").await;
        let actor = AuditActor::cli();
        set_store_bucket(
            &db.pool,
            &StoreName::main(),
            Some(&name("archive")),
            &actor,
            Utc::now(),
        )
        .await
        .expect("name it");
        create_catalog(&db.pool, "uses-archive").await;
        let other = tempfile::tempdir().expect("a second directory");
        let mut moved = fs_row("archive", other.path());
        moved.prefix = "sub".to_string();

        let refused = replace(&db.pool, &buckets, moved, &actor, Utc::now())
            .await
            .expect_err("the location of a used bucket");

        let OkfError::Refused { reason } = refused else {
            panic!("not a refusal: {refused:?}");
        };
        assert!(
            reason.contains("prefix") && reason.contains("root"),
            "{reason}"
        );
        assert!(
            !reason.contains(other.path().to_str().expect("UTF-8")),
            "{reason}"
        );
        let stored = by_name(&db.pool, &name("archive"))
            .await
            .expect("read")
            .expect("a row");
        assert_eq!(stored.root.as_deref(), Some(dir.path()));
        assert!(entries(&db.pool, "bucket.changed").await.is_empty());
    }

    #[tokio::test]
    async fn an_in_use_bucket_with_an_unreachable_new_root_gets_the_location_message() {
        let (db, _dir, buckets) = with_archive().await;
        let actor = AuditActor::cli();
        set_store_bucket(
            &db.pool,
            &StoreName::main(),
            Some(&name("archive")),
            &actor,
            Utc::now(),
        )
        .await
        .expect("name it");
        let nowhere = tempfile::tempdir()
            .expect("a directory")
            .path()
            .join("gone");

        let refused = replace(
            &db.pool,
            &buckets,
            fs_row("archive", &nowhere),
            &actor,
            Utc::now(),
        )
        .await
        .expect_err("a location change");

        let OkfError::Refused { reason } = refused else {
            panic!("not a refusal: {refused:?}");
        };
        assert!(
            reason.contains("cannot change while it is in use"),
            "{reason}"
        );
        assert!(!reason.contains("cannot be reached"), "{reason}");
    }

    #[tokio::test]
    async fn an_unchanged_put_does_not_probe() {
        let (db, dir, buckets) = with_archive().await;
        // The directory is gone, so a probe would be refused; an unchanged
        // `PUT` must not look.
        let row = fs_row("archive", dir.path());
        drop(dir);

        let (_, changed) = replace(&db.pool, &buckets, row, &AuditActor::cli(), Utc::now())
            .await
            .expect("an unchanged row is no change");

        assert!(!changed);
    }

    #[tokio::test]
    async fn an_unused_buckets_location_can_change() {
        let (db, _dir, buckets) = with_archive().await;
        let other = tempfile::tempdir().expect("a second directory");

        let (summary, changed) = replace(
            &db.pool,
            &buckets,
            fs_row("archive", other.path()),
            &AuditActor::cli(),
            Utc::now(),
        )
        .await
        .expect("move an unused bucket");

        assert!(changed);
        assert_eq!(summary.row.root.as_deref(), Some(other.path()));
    }

    #[tokio::test]
    async fn a_referenced_buckets_credential_and_download_mode_can_change() {
        let (db, dir, buckets) = with_archive().await;
        let actor = AuditActor::cli();
        set_store_bucket(
            &db.pool,
            &StoreName::main(),
            Some(&name("archive")),
            &actor,
            Utc::now(),
        )
        .await
        .expect("name it");
        create_catalog(&db.pool, "uses-archive").await;
        let mut changed_row = fs_row("archive", dir.path());
        changed_row.credential = "env:ARCHIVE".to_string();

        let (summary, changed) =
            replace(&db.pool, &buckets, changed_row.clone(), &actor, Utc::now())
                .await
                .expect("change the credential reference");
        let (_, again) = replace(&db.pool, &buckets, changed_row, &actor, Utc::now())
            .await
            .expect("the same settings");

        assert!(changed);
        assert!(!again, "the same settings are no change");
        assert_eq!(summary.row.credential, "env:ARCHIVE");
        assert_eq!(summary.catalogs, 1);
        assert_eq!(summary.stores, vec!["main".to_string()]);
        assert_eq!(entries(&db.pool, "bucket.changed").await.len(), 1);
    }

    #[tokio::test]
    async fn every_bucket_change_is_audited() {
        let (db, dir, buckets) = with_archive().await;
        let actor = AuditActor::cli();
        let mut changed_row = fs_row("archive", dir.path());
        changed_row.credential = "env:ARCHIVE".to_string();
        replace(&db.pool, &buckets, changed_row, &actor, Utc::now())
            .await
            .expect("change it");
        set_store_bucket(
            &db.pool,
            &StoreName::main(),
            Some(&name("archive")),
            &actor,
            Utc::now(),
        )
        .await
        .expect("name it");
        set_store_bucket(&db.pool, &StoreName::main(), None, &actor, Utc::now())
            .await
            .expect("clear it");
        remove(&db.pool, &name("archive"), &actor, Utc::now())
            .await
            .expect("remove it");

        let added = entries(&db.pool, "bucket.added").await;
        let changed = entries(&db.pool, "bucket.changed").await;
        let removed = entries(&db.pool, "bucket.removed").await;
        let store = entries(&db.pool, "store.bucket_changed").await;

        assert_eq!(added.len(), 1);
        assert_eq!(added[0].target_kind, "bucket");
        assert_eq!(added[0].target.as_deref(), Some("archive"));
        assert_eq!(changed.len(), 1);
        assert_eq!(
            changed[0].details["fields"],
            serde_json::json!(["credential"])
        );
        assert_eq!(removed.len(), 1);
        assert_eq!(store.len(), 2);
        assert_eq!(store[0].details["to"], "archive");
        assert_eq!(store[1].details["from"], "archive");
        // A reference is recorded by field name only, never a value.
        assert!(!changed[0].details.to_string().contains("ARCHIVE"));
    }

    #[tokio::test]
    async fn every_bucket_change_sends_an_invalidation() {
        let (db, dir, buckets) = with_archive().await;
        let actor = AuditActor::cli();
        let pool = db.pool.clone();
        let sent = crate::invalidate::testing::invalidations_of(&db.pool, async {
            let mut row = fs_row("archive", dir.path());
            row.credential = "env:ARCHIVE".to_string();
            replace(&pool, &buckets, row, &actor, Utc::now())
                .await
                .expect("change");
            remove(&pool, &name("archive"), &actor, Utc::now())
                .await
                .expect("remove");
        })
        .await;

        let wanted = Invalidation::bucket(&name("archive"));
        assert_eq!(sent, vec![wanted.clone(), wanted]);
    }

    #[tokio::test]
    async fn the_default_row_is_seeded_and_then_left_alone() {
        let db = test_db().await;
        let dir = tempfile::tempdir().expect("a temporary directory");
        let row = fs_row("default", dir.path());

        seed_default(&db.pool, &row, Utc::now())
            .await
            .expect("seed");
        seed_default(&db.pool, &row, Utc::now())
            .await
            .expect("seed again");

        assert_eq!(
            by_name(&db.pool, &name("default")).await.expect("read"),
            Some(row)
        );
        assert_eq!(entries(&db.pool, "bucket.added").await.len(), 1);
        assert!(entries(&db.pool, "bucket.changed").await.is_empty());
    }

    #[tokio::test]
    async fn startup_refuses_a_location_change_to_a_referenced_default() {
        let db = test_db().await;
        let dir = tempfile::tempdir().expect("a temporary directory");
        let row = fs_row("default", dir.path());
        seed_default(&db.pool, &row, Utc::now())
            .await
            .expect("seed");
        create_catalog(&db.pool, "uses-default").await;
        let elsewhere = tempfile::tempdir().expect("a second directory");
        let moved = fs_row("default", elsewhere.path());
        let mut retuned = row.clone();
        retuned.credential = "env:DEFAULT_BUCKET".to_string();

        let refused = seed_default(&db.pool, &moved, Utc::now()).await;
        let allowed = seed_default(&db.pool, &retuned, Utc::now()).await;

        let Err(OkfError::Refused { reason }) = refused else {
            panic!("not a refusal: {refused:?}");
        };
        assert!(reason.contains("root"), "{reason}");
        allowed.expect("a credential change is allowed");
        let stored = by_name(&db.pool, &name("default"))
            .await
            .expect("read")
            .expect("a row");
        assert_eq!(stored.root.as_deref(), Some(dir.path()));
        assert_eq!(stored.credential, "env:DEFAULT_BUCKET");
    }

    #[tokio::test]
    async fn startup_refuses_a_catalog_naming_a_missing_bucket() {
        let db = test_db().await;
        let dir = tempfile::tempdir().expect("a temporary directory");
        create_catalog(&db.pool, "orphan").await;
        sqlx::query("UPDATE catalogs SET bucket = 'gone' WHERE name = 'orphan'")
            .execute(&db.pool)
            .await
            .expect("point the catalog at a bucket that has no row");
        let config = crate::config::Config {
            attachments: crate::config::AttachmentsConfig {
                enabled: true,
                default_bucket: Some(fs_row("default", dir.path())),
                ..crate::config::AttachmentsConfig::default()
            },
            ..crate::config::Config::default()
        };

        let refused = crate::app::App::load(
            db.pool.clone(),
            config.clone(),
            std::sync::Arc::new(crate::clock::SystemClock),
        )
        .await;
        let disabled = crate::app::App::load(
            db.pool.clone(),
            crate::config::Config::default(),
            std::sync::Arc::new(crate::clock::SystemClock),
        )
        .await;

        let Err(OkfError::Refused { reason }) = refused else {
            panic!("start-up did not refuse");
        };
        assert!(reason.contains("gone"), "{reason}");
        assert!(disabled.is_ok(), "with attachments off nothing is read");
        assert!(
            by_name(&db.pool, &name("default"))
                .await
                .expect("read")
                .is_some(),
            "the default row was seeded before the check"
        );
    }
}
