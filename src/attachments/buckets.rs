//! Bucket types: where an attachment's bytes live (an S3-compatible bucket or
//! a local directory), and [`Buckets`], the registry that reads the rows of the
//! account database's `buckets` table and builds one client per bucket.
//!
//! The registry mirrors [`crate::stores::Stores`]: a moka cache of rows and one
//! of clients, each filled by a single flight (callers that ask for one bucket
//! together share one load), and emptied per bucket by
//! [`crate::invalidate::Invalidation::Bucket`] ([`Buckets::forget`]).

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use url::Url;
use uuid::Uuid;

use crate::attachments::credentials::AwsAccess;
use crate::attachments::store::filesystem::FilesystemStore;
use crate::attachments::store::s3::S3Store;
use crate::attachments::store::{AttachmentError, AttachmentStore, ObjectKey};
use crate::error::OkfError;
use crate::store::buckets as rows;
use crate::stores::is_name_slug;
use crate::telemetry::subscriber::split_event;

/// The most buckets whose rows (and, separately, clients) one replica keeps.
/// A server has a handful; the bound only keeps a hand-filled table from
/// growing a cache without limit.
const MAX_CACHED_BUCKETS: u64 = 256;

/// The name of the bucket every catalog uses unless its store names another.
pub const DEFAULT_BUCKET: &str = "default";

/// The `credential` of a bucket that uses the ambient AWS credential chain.
const DEFAULT_CREDENTIAL: &str = "default-chain";

/// A bucket's name, as on its `buckets` row: lowercase letters, digits and
/// hyphens, 1 to 63 characters, the same rule as a store's name.
// The field is private, so a `BucketName` in hand is always valid.
// `try_from = "String"` makes serde validate through `TryFrom` when reading.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String")]
pub struct BucketName(String);

impl BucketName {
    /// Checks a bucket name.
    ///
    /// # Arguments
    /// * `name` - the text to check.
    ///
    /// # Returns
    /// The name, if it matches `^[a-z0-9-]+$` and is at most 63 characters.
    ///
    /// # Errors
    /// [`OkfError::Refused`] naming the rule, never the rejected text.
    #[tracing::instrument(level = "trace", skip_all)]
    pub fn new(name: &str) -> Result<Self, OkfError> {
        if is_name_slug(name) {
            Ok(Self(name.to_string()))
        } else {
            Err(OkfError::Refused {
                reason:
                    "a bucket name is 1 to 63 characters: lowercase letters, digits and hyphens"
                        .to_string(),
            })
        }
    }

    /// The `default` bucket.
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(uninstrumented_fn, reason = "returns a constant")
    )]
    pub fn default_bucket() -> Self {
        Self(DEFAULT_BUCKET.to_string())
    }

    /// The name as text.
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(uninstrumented_fn, reason = "one-line accessor")
    )]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for BucketName {
    type Error = OkfError;

    /// [`BucketName::new`] for an owned string, so deserialization validates.
    ///
    /// # Arguments
    /// * `name` - the text to check.
    ///
    /// # Returns
    /// The name, if valid.
    ///
    /// # Errors
    /// [`OkfError::Refused`], as [`BucketName::new`].
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(uninstrumented_fn, reason = "delegates to the instrumented `new`")
    )]
    fn try_from(name: String) -> Result<Self, Self::Error> {
        Self::new(&name)
    }
}

impl std::fmt::Display for BucketName {
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(uninstrumented_fn, reason = "trivial conversion to text")
    )]
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// Where a bucket's objects are kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BucketBackend {
    /// An S3-compatible object store.
    S3,
    /// A directory on the local disk (single-node and test setups).
    Filesystem,
}

/// How a download reaches the caller.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DownloadMode {
    /// A presigned URL that points the caller at the bucket.
    Presign,
    /// The server streams the bytes itself.
    Proxy,
}

/// One `buckets` row. `[attachments.default_bucket]` deserializes into it with
/// `name` fixed to `default`; [`BucketRow::validate`] enforces the table's
/// `buckets_backend_shape` check.
// `deny_unknown_fields`: a misspelt key is a parse error, not a silent default.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BucketRow {
    /// The bucket's name (`default` for the configured one).
    #[serde(default = "BucketName::default_bucket")]
    pub name: BucketName,
    /// Where its objects are kept.
    pub backend: BucketBackend,
    /// The S3 bucket (S3 only).
    #[serde(default)]
    pub bucket: Option<String>,
    /// The S3 region, if not taken from the environment.
    #[serde(default)]
    pub region: Option<String>,
    /// An S3-compatible service's endpoint, if not AWS.
    #[serde(default)]
    pub endpoint: Option<Url>,
    /// The endpoint callers reach when it differs from `endpoint` (presigned URLs).
    #[serde(default)]
    pub public_endpoint: Option<Url>,
    /// Address the bucket as `endpoint/bucket` instead of `bucket.endpoint`.
    #[serde(default)]
    pub force_path_style: bool,
    /// The directory holding the objects (filesystem only).
    #[serde(default)]
    pub root: Option<PathBuf>,
    /// How downloads reach callers (a filesystem bucket must proxy).
    #[serde(default = "default_download")]
    pub download: DownloadMode,
    /// A key prefix inside the bucket or directory.
    #[serde(default)]
    pub prefix: String,
    /// Which credentials open the bucket: `default-chain` or a named source.
    #[serde(default = "default_credential")]
    pub credential: String,
}

/// serde's default for [`BucketRow::download`].
#[cfg_attr(
    dylint_lib = "hyp_tracing",
    allow(uninstrumented_fn, reason = "returns a constant")
)]
pub(crate) fn default_download() -> DownloadMode {
    DownloadMode::Presign
}

/// serde's default for [`BucketRow::credential`].
#[cfg_attr(
    dylint_lib = "hyp_tracing",
    allow(uninstrumented_fn, reason = "returns a constant")
)]
pub(crate) fn default_credential() -> String {
    DEFAULT_CREDENTIAL.to_string()
}

impl BucketRow {
    /// Checks the row's backend shape, as the `buckets_backend_shape` constraint does.
    ///
    /// # Returns
    /// `Ok(())` when an S3 row has a `bucket` and no `root`, a filesystem row
    /// has a `root`, no `bucket` and `download = proxy`, and no endpoint carries
    /// a user name or password.
    ///
    /// # Errors
    /// [`OkfError::Refused`] naming the broken rule.
    #[tracing::instrument(level = "trace", skip_all)]
    pub fn validate(&self) -> Result<(), OkfError> {
        let refuse = |reason: &str| {
            Err(OkfError::Refused {
                reason: reason.to_string(),
            })
        };
        // A key pair in a URL would be shown wherever the row is: credentials
        // go in `credential`, as a reference.
        for url in [&self.endpoint, &self.public_endpoint]
            .into_iter()
            .flatten()
        {
            if !url.username().is_empty() || url.password().is_some() {
                return refuse("an endpoint takes no user name or password; use `credential`");
            }
        }
        match self.backend {
            BucketBackend::S3 => {
                if self.bucket.as_deref().is_none_or(str::is_empty) {
                    return refuse("an s3 bucket needs `bucket`");
                }
                if self.root.is_some() {
                    return refuse("an s3 bucket takes no `root`");
                }
            }
            BucketBackend::Filesystem => {
                if self.root.is_none() {
                    return refuse("a filesystem bucket needs `root`");
                }
                if self.bucket.is_some() {
                    return refuse("a filesystem bucket takes no `bucket`");
                }
                if self.download != DownloadMode::Proxy {
                    return refuse("a filesystem bucket must set `download = \"proxy\"`");
                }
            }
        }
        Ok(())
    }
}

/// Why a bucket's row or client could not be loaded, shared between the callers
/// that asked together (moka hands each an `Arc` of it).
#[derive(Debug)]
enum LoadFailure {
    /// No row of that name, or it was removed.
    Missing,
    /// The account database could not be read.
    Registry,
    /// The client could not be built; the text is [`AttachmentError`]'s, which
    /// is non-secret by construction.
    Build(String),
}

/// The registry of buckets: each row read once and each client built once per
/// replica, until a change of that row is heard.
///
/// Cloning is cheap: the clones share one set of caches (an `Arc` inside, as
/// [`crate::stores::Stores`] does).
#[derive(Clone)]
pub struct Buckets {
    inner: Arc<BucketsInner>,
}

/// What every clone of [`Buckets`] shares.
struct BucketsInner {
    /// The account database, which holds the `buckets` rows.
    accounts: PgPool,
    /// The environment and AWS clients a row's credential is resolved with.
    aws: AwsAccess,
    /// Rows by name.
    rows: moka::future::Cache<BucketName, BucketRow>,
    /// Clients by name, one per bucket.
    clients: moka::future::Cache<BucketName, Arc<dyn AttachmentStore>>,
    /// How many times anything was forgotten: a load that a forget overtook
    /// is returned but not kept, so the next call reads the new row.
    forgets: AtomicU64,
}

impl std::fmt::Debug for Buckets {
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(uninstrumented_fn, reason = "a Debug impl")
    )]
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("Buckets").finish_non_exhaustive()
    }
}

impl Buckets {
    /// An empty registry.
    ///
    /// # Arguments
    /// * `accounts` - a pool on the account database.
    /// * `aws` - how an S3 bucket's credentials are found.
    ///
    /// # Returns
    /// The registry.
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(uninstrumented_fn, reason = "builds empty caches, no I/O")
    )]
    pub fn new(accounts: PgPool, aws: AwsAccess) -> Self {
        Self {
            inner: Arc::new(BucketsInner {
                accounts,
                aws,
                rows: moka::future::Cache::builder()
                    .max_capacity(MAX_CACHED_BUCKETS)
                    .build(),
                clients: moka::future::Cache::builder()
                    .max_capacity(MAX_CACHED_BUCKETS)
                    .build(),
                forgets: AtomicU64::new(0),
            }),
        }
    }

    /// The bucket's client, built on first use. Callers that ask for one
    /// bucket together share one build; a failed build is not remembered.
    ///
    /// # Arguments
    /// * `bucket` - the bucket's name.
    ///
    /// # Returns
    /// The store (cheap to clone).
    ///
    /// # Errors
    /// [`OkfError::AttachmentsUnavailable`] when the bucket has no row or its
    /// client cannot be built (the detail is logged with the bucket's name, on
    /// the local side only); [`OkfError::Busy`] when the account database
    /// could not be read.
    #[tracing::instrument(level = "debug", skip_all)]
    pub async fn get(&self, bucket: &BucketName) -> Result<Arc<dyn AttachmentStore>, OkfError> {
        let ran = AtomicBool::new(false);
        let forgets_before = self.inner.forgets.load(Ordering::SeqCst);
        let result = self
            .inner
            .clients
            .try_get_with(bucket.clone(), async {
                ran.store(true, Ordering::SeqCst);
                let row = self.load_row(bucket).await?;
                self.build(&row).await.map_err(|error| {
                    // Only the detail: `into_okf` adds the rest when it logs.
                    LoadFailure::Build(match error {
                        AttachmentError::Unavailable(detail) => detail,
                        other => other.to_string(),
                    })
                })
            })
            .await;
        if ran.load(Ordering::SeqCst) && self.inner.forgets.load(Ordering::SeqCst) != forgets_before
        {
            self.inner.clients.invalidate(bucket).await;
        }
        result.map_err(|failure| failure_to_error(bucket, &failure))
    }

    /// The bucket's row, read on first use.
    ///
    /// # Arguments
    /// * `bucket` - the bucket's name.
    ///
    /// # Returns
    /// The row.
    ///
    /// # Errors
    /// As [`Buckets::get`], except that no client is built.
    #[tracing::instrument(level = "debug", skip_all)]
    pub async fn row(&self, bucket: &BucketName) -> Result<BucketRow, OkfError> {
        let ran = AtomicBool::new(false);
        let forgets_before = self.inner.forgets.load(Ordering::SeqCst);
        let result = self
            .inner
            .rows
            .try_get_with(bucket.clone(), async {
                ran.store(true, Ordering::SeqCst);
                self.load_row(bucket).await
            })
            .await;
        if ran.load(Ordering::SeqCst) && self.inner.forgets.load(Ordering::SeqCst) != forgets_before
        {
            self.inner.rows.invalidate(bucket).await;
        }
        result.map_err(|failure| failure_to_error(bucket, &failure))
    }

    /// Reads one row from the account database, uncached.
    ///
    /// # Errors
    /// [`LoadFailure::Missing`] for no such row; [`LoadFailure::Registry`]
    /// for a failed or undecodable read (logged here).
    #[tracing::instrument(level = "debug", skip_all)]
    async fn load_row(&self, bucket: &BucketName) -> Result<BucketRow, LoadFailure> {
        match rows::by_name(&self.inner.accounts, bucket).await {
            Ok(Some(row)) => Ok(row),
            Ok(None) => Err(LoadFailure::Missing),
            Err(error) => {
                split_event!(
                    warn,
                    {},
                    { bucket = %bucket, error = %error, },
                    "a bucket's row could not be read"
                );
                Err(LoadFailure::Registry)
            }
        }
    }

    /// Builds the client a row describes.
    ///
    /// # Arguments
    /// * `row` - the bucket.
    ///
    /// # Returns
    /// The store.
    ///
    /// # Errors
    /// [`AttachmentError::Unavailable`] when the backend cannot be opened: a
    /// filesystem root that is not a writable directory, an S3 credential
    /// that cannot be found.
    #[tracing::instrument(level = "debug", skip_all)]
    async fn build(&self, row: &BucketRow) -> Result<Arc<dyn AttachmentStore>, AttachmentError> {
        match row.backend {
            BucketBackend::S3 => Ok(Arc::new(S3Store::new(row, &self.inner.aws).await?)),
            BucketBackend::Filesystem => {
                let root = row.root.clone().ok_or_else(|| {
                    AttachmentError::Unavailable("the filesystem bucket has no root".to_string())
                })?;
                let prefix = row.prefix.clone();
                // `FilesystemStore::new` makes blocking file-system calls, so it
                // runs on tokio's blocking pool, not on an async worker thread.
                let store =
                    tokio::task::spawn_blocking(move || FilesystemStore::new(&root, &prefix))
                        .await
                        .map_err(|_| {
                            AttachmentError::Unavailable(
                                "the client build was interrupted".to_string(),
                            )
                        })??;
                Ok(Arc::new(store))
            }
        }
    }

    /// Checks that a proposed row can be used: builds its client (uncached) and
    /// asks the backend for a key that does not exist, which an unreachable
    /// bucket, a refused credential or an unusable directory fails.
    ///
    /// A `HEAD` carries no body, so a missing S3 bucket and a missing key look
    /// alike to the backend: this proves the endpoint and the credentials
    /// answer, not that the bucket exists.
    ///
    /// # Arguments
    /// * `row` - the bucket as it would be stored.
    ///
    /// # Errors
    /// [`OkfError::Refused`] with fixed text that names no host, path or
    /// credential; the cause is logged on the local side with the bucket's name.
    #[tracing::instrument(level = "debug", skip_all)]
    pub async fn probe(&self, row: &BucketRow) -> Result<(), OkfError> {
        let outcome = async {
            let store = self.build(row).await?;
            store
                .head(&ObjectKey::tmp(&row.prefix, Uuid::new_v4()))
                .await
                .map(|_| ())
        }
        .await;
        outcome.map_err(|error| {
            split_event!(
                warn,
                {},
                { bucket = %row.name, detail = %error, },
                "a bucket could not be reached with the given settings"
            );
            OkfError::Refused {
                reason: "the bucket cannot be reached with these settings; check the endpoint, \
                         region, directory and credential"
                    .to_string(),
            }
        })
    }

    /// Makes `store` the client a bucket's next uses get, so a test can put a
    /// [`crate::attachments::store::memory::MemoryStore`] behind a bucket row
    /// whose backend it could not otherwise reach (an S3 row that presigns).
    ///
    /// # Arguments
    /// * `bucket` - the bucket's name.
    /// * `store` - the client to use.
    #[cfg(test)]
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(uninstrumented_fn, reason = "a test hook: one cache insert")
    )]
    pub(crate) async fn install_for_test(
        &self,
        bucket: &BucketName,
        store: Arc<dyn AttachmentStore>,
    ) {
        self.inner.clients.insert(bucket.clone(), store).await;
    }

    /// Drops a bucket's cached row and client, so the next use reads the row
    /// again and builds a new client (called when a `buckets` row changes). A
    /// request that holds the old client finishes on it.
    ///
    /// # Arguments
    /// * `bucket` - the bucket's name.
    #[tracing::instrument(level = "debug", skip_all)]
    pub async fn forget(&self, bucket: &BucketName) {
        self.inner.forgets.fetch_add(1, Ordering::SeqCst);
        self.inner.rows.invalidate(bucket).await;
        self.inner.clients.invalidate(bucket).await;
        self.inner.rows.run_pending_tasks().await;
        self.inner.clients.run_pending_tasks().await;
    }

    /// Drops every bucket's row and client: what a replica does when it may
    /// have missed `buckets` changes (the change feed reconnected).
    #[tracing::instrument(level = "debug", skip_all)]
    pub async fn forget_all(&self) {
        self.inner.forgets.fetch_add(1, Ordering::SeqCst);
        // Each entry by name, not `invalidate_all`: moka only marks entries
        // stale on `invalidate_all` and drops them later. The names are
        // collected first: `iter` borrows the cache, and the borrow must not
        // be held across an `.await`.
        let names: Vec<Arc<BucketName>> = self.inner.rows.iter().map(|(name, _)| name).collect();
        for name in &names {
            self.inner.rows.invalidate(name.as_ref()).await;
        }
        let names: Vec<Arc<BucketName>> = self.inner.clients.iter().map(|(name, _)| name).collect();
        for name in &names {
            self.inner.clients.invalidate(name.as_ref()).await;
        }
        self.inner.rows.run_pending_tasks().await;
        self.inner.clients.run_pending_tasks().await;
    }
}

/// The error a failed load answers with.
///
/// # Arguments
/// * `bucket` - the bucket asked for.
/// * `failure` - what the load reported.
///
/// # Returns
/// [`OkfError::AttachmentsUnavailable`] for a missing row or a client that
/// cannot be built (logged with the bucket's name), [`OkfError::Busy`] for an
/// unreadable registry.
#[tracing::instrument(level = "trace", skip_all)]
fn failure_to_error(bucket: &BucketName, failure: &LoadFailure) -> OkfError {
    match failure {
        LoadFailure::Missing => OkfError::attachments_unavailable(bucket),
        LoadFailure::Registry => OkfError::Busy {
            reason: "the bucket registry could not be read".to_string(),
        },
        LoadFailure::Build(detail) => AttachmentError::Unavailable(detail.clone()).into_okf(bucket),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s3_row() -> BucketRow {
        BucketRow {
            name: BucketName::default_bucket(),
            backend: BucketBackend::S3,
            bucket: Some("attachments".to_string()),
            region: None,
            endpoint: None,
            public_endpoint: None,
            force_path_style: false,
            root: None,
            download: DownloadMode::Presign,
            prefix: String::new(),
            credential: DEFAULT_CREDENTIAL.to_string(),
        }
    }

    #[test]
    fn bucket_names_follow_store_name_rules() {
        for good in ["default", "acme", "a-1", &"a".repeat(63)] {
            assert!(BucketName::new(good).is_ok(), "{good}");
            assert!(crate::stores::StoreName::parse(good).is_ok(), "{good}");
        }
        for bad in ["", "Acme", "a_b", "a b", "a/b", &"a".repeat(64)] {
            assert!(BucketName::new(bad).is_err(), "{bad}");
            assert!(crate::stores::StoreName::parse(bad).is_err(), "{bad}");
        }
        let parsed: Result<BucketName, _> = serde_json::from_str("\"Not Valid\"");
        assert!(parsed.is_err(), "deserializing validates");
    }

    #[test]
    fn filesystem_default_bucket_must_proxy() {
        let mut row = s3_row();
        row.backend = BucketBackend::Filesystem;
        row.bucket = None;
        row.root = Some(PathBuf::from("/var/lib/okf-attachments"));
        row.download = DownloadMode::Presign;
        assert!(row.validate().is_err());

        row.download = DownloadMode::Proxy;
        assert!(row.validate().is_ok());
    }

    #[test]
    fn backend_shape_rejects_mixed_rows() {
        let mut row = s3_row();
        assert!(row.validate().is_ok());
        row.root = Some(PathBuf::from("/x"));
        assert!(row.validate().is_err(), "s3 with a root");
        row.root = None;
        row.bucket = None;
        assert!(row.validate().is_err(), "s3 without a bucket");

        let mut fs = s3_row();
        fs.backend = BucketBackend::Filesystem;
        fs.download = DownloadMode::Proxy;
        assert!(fs.validate().is_err(), "filesystem without a root");
        fs.root = Some(PathBuf::from("/x"));
        assert!(fs.validate().is_err(), "filesystem with a bucket");
    }
}
