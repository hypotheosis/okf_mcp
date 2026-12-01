//! Bucket types: where an attachment's bytes live (an S3-compatible bucket or
//! a local directory). Task 1 holds the types the configuration and the error
//! need; the registry that caches rows and clients (`Buckets`) is Task 6.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use url::Url;

use crate::error::OkfError;
use crate::stores::is_name_slug;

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
fn default_download() -> DownloadMode {
    DownloadMode::Presign
}

/// serde's default for [`BucketRow::credential`].
#[cfg_attr(
    dylint_lib = "hyp_tracing",
    allow(uninstrumented_fn, reason = "returns a constant")
)]
fn default_credential() -> String {
    DEFAULT_CREDENTIAL.to_string()
}

impl BucketRow {
    /// Checks the row's backend shape, as the `buckets_backend_shape` constraint does.
    ///
    /// # Returns
    /// `Ok(())` when an S3 row has a `bucket` and no `root`, and a filesystem row
    /// has a `root`, no `bucket` and `download = proxy`.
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
