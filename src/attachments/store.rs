//! Where attachment bytes live: the [`AttachmentStore`] trait and its backends.
//!
//! A backend keeps opaque objects under [`ObjectKey`]s. It never sees a catalog name, a
//! filename or a manifest: the ingest pipeline (a later task) decides what to store and
//! when, and the digest lock (plan P6) serialises the callers that delete or rely on an
//! object. Backends here:
//!
//! * [`memory::MemoryStore`], a fake for tests (it holds whole objects, which is why it is
//!   not for production);
//! * [`filesystem::FilesystemStore`], a directory on one local filesystem;
//! * the S3 backend, added by Task 5.
//!
//! [`conformance`] holds the test suite every backend must pass, as a macro.
//!
//! Memory is bounded: [`AttachmentStore::put_stream`] and [`AttachmentStore::get_stream`]
//! move one chunk at a time and never hold a whole object (the memory fake excepted).

pub mod conformance;
pub mod filesystem;
pub mod memory;
pub mod s3;

use std::pin::Pin;
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use chrono::{DateTime, Utc};
use futures_util::Stream;
use sha2::{Digest as _, Sha256};
use url::Url;
use uuid::Uuid;

use crate::attachments::buckets::BucketName;
use crate::attachments::manifest::Digest;
use crate::error::OkfError;
use crate::telemetry::subscriber::split_event;

/// A body that arrives, or leaves, one chunk at a time.
///
/// In Rust a `Stream` is the async counterpart of an iterator: `.next().await` yields the
/// next chunk, or `None` at the end. `Pin<Box<dyn ...>>` is the usual way to hand one
/// around without naming its concrete type; `Send` lets it cross threads.
pub type BodyStream = Pin<Box<dyn Stream<Item = Result<Bytes, std::io::Error>> + Send>>;

/// A [`BodyStream`] that yields `data` as one chunk.
///
/// # Arguments
/// * `data` - the whole body.
///
/// # Returns
/// The stream.
#[cfg_attr(
    dylint_lib = "hyp_tracing",
    allow(uninstrumented_fn, reason = "one-line constructor")
)]
pub fn body_from_bytes(data: Bytes) -> BodyStream {
    body_from_chunks(vec![data])
}

/// A [`BodyStream`] that yields each of `chunks` in order.
///
/// # Arguments
/// * `chunks` - the chunks, in order.
///
/// # Returns
/// The stream.
#[cfg_attr(
    dylint_lib = "hyp_tracing",
    allow(uninstrumented_fn, reason = "one-line constructor")
)]
pub fn body_from_chunks(chunks: Vec<Bytes>) -> BodyStream {
    Box::pin(futures_util::stream::iter(chunks.into_iter().map(Ok)))
}

/// The key of one object in a bucket. Built only by [`ObjectKey::blob`] and
/// [`ObjectKey::tmp`], from numbers, a digest and a uuid, so it never holds user input
/// (plan P1). The bucket's configured prefix is the only free text in it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ObjectKey(String);

impl ObjectKey {
    /// `tail` under `prefix`, with the prefix's surrounding slashes ignored.
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(uninstrumented_fn, reason = "pure string join")
    )]
    fn under(prefix: &str, tail: &str) -> String {
        let prefix = prefix.trim_matches('/');
        if prefix.is_empty() {
            tail.to_string()
        } else {
            format!("{prefix}/{tail}")
        }
    }

    /// The key of the content object for `digest` in a catalog:
    /// `{prefix}/catalogs/{catalog id}/sha256/{hex digest}`.
    ///
    /// # Arguments
    /// * `prefix` - the bucket's key prefix (may be empty).
    /// * `catalog_id` - the registry's catalog id (`catalogs.id`).
    /// * `digest` - the SHA-256 of the content.
    ///
    /// # Returns
    /// The key.
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(uninstrumented_fn, reason = "one-line constructor")
    )]
    pub fn blob(prefix: &str, catalog_id: i64, digest: &Digest) -> Self {
        Self(Self::under(
            prefix,
            &format!("catalogs/{catalog_id}/sha256/{digest}"),
        ))
    }

    /// The key of a temporary upload object: `{prefix}/tmp/{upload id}`.
    ///
    /// # Arguments
    /// * `prefix` - the bucket's key prefix (may be empty).
    /// * `upload` - the upload's id (the intent row's id).
    ///
    /// # Returns
    /// The key.
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(uninstrumented_fn, reason = "one-line constructor")
    )]
    pub fn tmp(prefix: &str, upload: Uuid) -> Self {
        Self(Self::under(prefix, &format!("tmp/{upload}")))
    }

    /// The common start of every temporary key under `prefix`, ending in `/`.
    ///
    /// # Arguments
    /// * `prefix` - the bucket's key prefix (may be empty).
    ///
    /// # Returns
    /// `{prefix}/tmp/`, or `tmp/` for an empty prefix.
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(uninstrumented_fn, reason = "one-line constructor")
    )]
    pub fn tmp_prefix(prefix: &str) -> String {
        Self::under(prefix, "tmp/")
    }

    /// The key as text.
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(uninstrumented_fn, reason = "one-line accessor")
    )]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for ObjectKey {
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(uninstrumented_fn, reason = "trivial conversion to text")
    )]
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// What one [`AttachmentStore::sweep_tmp`] call removed, for the housekeeping log line.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TmpSweep {
    /// Object versions (and delete markers) removed.
    pub versions_deleted: u64,
    /// Incomplete multipart uploads aborted (S3 only).
    pub uploads_aborted: u64,
}

/// A backend failure. Neither `Display` nor `Debug` ever carries a credential, a
/// presigned URL or object bytes: [`AttachmentError::Unavailable`]'s text is built from an
/// error's kind (or an S3 service code) only, never from its message.
#[derive(Debug, thiserror::Error)]
pub enum AttachmentError {
    /// The body passed `put_stream`'s `max`.
    #[error("object exceeds {max} bytes")]
    TooLarge {
        /// The cap that was passed.
        max: u64,
    },
    /// `get_stream` (or `promote`) found no object at the key.
    #[error("object not found")]
    NotFound,
    /// Network, credentials, timeout or I/O.
    #[error("object store unavailable: {0}")]
    Unavailable(String),
}

impl AttachmentError {
    /// An [`AttachmentError::Unavailable`] from an I/O error, naming only its kind.
    ///
    /// # Arguments
    /// * `error` - the I/O error; its message is dropped, as it may name a path.
    ///
    /// # Returns
    /// The error.
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(uninstrumented_fn, reason = "one-line constructor")
    )]
    pub fn from_io(error: &std::io::Error) -> Self {
        AttachmentError::Unavailable(format!("i/o error: {}", error.kind()))
    }

    /// The error as the API's [`OkfError`].
    ///
    /// `TooLarge` becomes [`OkfError::AttachmentTooLarge`]. `NotFound` and `Unavailable`
    /// become [`OkfError::AttachmentsUnavailable`], logging the detail at WARN with the
    /// bucket's name in the local half of the event only. A caller that treats a missing
    /// object differently (the download route's 404) matches `NotFound` first.
    ///
    /// # Arguments
    /// * `bucket` - the bucket the failing store belongs to.
    ///
    /// # Returns
    /// The error to answer with.
    #[tracing::instrument(level = "trace", skip_all)]
    pub fn into_okf(self, bucket: &BucketName) -> OkfError {
        match self {
            AttachmentError::TooLarge { max } => OkfError::AttachmentTooLarge { max },
            AttachmentError::NotFound | AttachmentError::Unavailable(_) => {
                split_event!(
                    warn,
                    {},
                    { bucket = %bucket, detail = %self, },
                    "an attachment bucket failed"
                );
                OkfError::AttachmentsUnavailable {
                    bucket: bucket.clone(),
                }
            }
        }
    }
}

/// Counts and hashes a body as it passes, and refuses it once it is longer than `max`.
///
/// Both backends use it so the cap and the digest mean the same thing everywhere.
#[derive(Debug)]
pub struct BodyHasher {
    hasher: Sha256,
    size: u64,
    max: u64,
}

impl BodyHasher {
    /// A hasher for a body of at most `max` bytes.
    ///
    /// # Arguments
    /// * `max` - the longest body accepted.
    ///
    /// # Returns
    /// The hasher.
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(uninstrumented_fn, reason = "one-line constructor")
    )]
    pub fn new(max: u64) -> Self {
        Self {
            hasher: Sha256::new(),
            size: 0,
            max,
        }
    }

    /// Adds one chunk.
    ///
    /// # Arguments
    /// * `chunk` - the next bytes of the body.
    ///
    /// # Errors
    /// [`AttachmentError::TooLarge`] as soon as the body passes `max`; the chunk is not
    /// hashed, so the caller should stop writing.
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(
            uninstrumented_fn,
            reason = "hot per-chunk loop: a span per chunk costs more than it says"
        )
    )]
    pub fn push(&mut self, chunk: &[u8]) -> Result<(), AttachmentError> {
        // `usize` to `u64` cannot fail on any platform Rust supports; saturate anyway.
        let length = u64::try_from(chunk.len()).unwrap_or(u64::MAX);
        match self.size.checked_add(length) {
            Some(total) if total <= self.max => {
                self.size = total;
                self.hasher.update(chunk);
                Ok(())
            }
            _ => Err(AttachmentError::TooLarge { max: self.max }),
        }
    }

    /// Ends the body.
    ///
    /// # Returns
    /// The SHA-256 of everything pushed and its length.
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(uninstrumented_fn, reason = "one-line conversion")
    )]
    pub fn finish(self) -> (Digest, u64) {
        (Digest::from_bytes(self.hasher.finalize().into()), self.size)
    }
}

/// A bucket's object store.
///
/// Callers hold the digest lock (plan P6) around every call that deletes an object or
/// relies on one existing, so a backend need not serialise them itself.
#[async_trait]
pub trait AttachmentStore: Send + Sync + std::fmt::Debug {
    /// Streams `body` to `key`, at most `max` bytes; returns the SHA-256 and size.
    ///
    /// The object appears at `key` only once it is complete. A body over `max`, a stream
    /// that fails, or a store failure while installing leaves no object (or partial file)
    /// behind, on a best-effort basis for the removal after a late install failure.
    ///
    /// # Errors
    /// [`AttachmentError::TooLarge`] when the body passes `max`;
    /// [`AttachmentError::Unavailable`] when the store or the body stream fails.
    async fn put_stream(
        &self,
        key: &ObjectKey,
        body: BodyStream,
        max: u64,
    ) -> Result<(Digest, u64), AttachmentError>;

    /// Copies `from` to `to` unless `to` exists. Leaves `from`: the caller deletes it after
    /// its commit, with `delete_all_versions` (plan P4). Promoting twice is harmless.
    ///
    /// A failed promote may leave a complete `to` in place (it can be shared content, so it
    /// is never removed); the retry finds it and returns `Ok`. It never leaves a partial one.
    ///
    /// # Errors
    /// [`AttachmentError::NotFound`] when `to` is absent and `from` is too;
    /// [`AttachmentError::Unavailable`] otherwise.
    async fn promote(&self, from: &ObjectKey, to: &ObjectKey) -> Result<(), AttachmentError>;

    /// The size of the object at `key`, or `None` when there is none.
    ///
    /// # Errors
    /// [`AttachmentError::Unavailable`] when the store fails.
    async fn head(&self, key: &ObjectKey) -> Result<Option<u64>, AttachmentError>;

    /// The object at `key`, one chunk at a time.
    ///
    /// # Errors
    /// [`AttachmentError::NotFound`] when there is no object;
    /// [`AttachmentError::Unavailable`] when the store fails. A failure while the body is
    /// read arrives as an `Err` item of the stream.
    async fn get_stream(&self, key: &ObjectKey) -> Result<BodyStream, AttachmentError>;

    /// Deletes every version of `key` (versioned buckets) or the object. Deleting an
    /// absent key succeeds.
    ///
    /// # Errors
    /// [`AttachmentError::Unavailable`] when the store fails.
    async fn delete_all_versions(&self, key: &ObjectKey) -> Result<(), AttachmentError>;

    /// A time-limited URL the caller can fetch `key` from directly, or `None` for a backend
    /// that cannot presign (the filesystem).
    ///
    /// The URL is signed as of `signed_at`, not of the moment the call runs, so it works
    /// until `signed_at + ttl` (rounded down to the second) however long the call took to
    /// get here. The caller passes a time it observed before it checked the object may be
    /// served (issue #1504: `get_attachment` reads it before the blob row).
    ///
    /// # Arguments
    /// * `key` - the object.
    /// * `signed_at` - the instant the URL is signed as of; it is valid from then.
    /// * `ttl` - how long after `signed_at` the URL works.
    /// * `disposition` - the `Content-Disposition` the response should carry.
    ///
    /// # Errors
    /// [`AttachmentError::Unavailable`] when signing fails.
    async fn presign_get(
        &self,
        key: &ObjectKey,
        signed_at: DateTime<Utc>,
        ttl: Duration,
        disposition: &str,
    ) -> Result<Option<Url>, AttachmentError>;

    /// Removes everything under `{prefix}/tmp/` started before `older_than`: every object
    /// version and delete marker, and (S3) every incomplete multipart upload, via
    /// `ListMultipartUploads` + `AbortMultipartUpload`. The only recovery a crashed upload
    /// needs (plan P8).
    ///
    /// # Errors
    /// [`AttachmentError::Unavailable`] when the store fails.
    async fn sweep_tmp(&self, older_than: DateTime<Utc>) -> Result<TmpSweep, AttachmentError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn digest() -> Digest {
        Digest::from_bytes([0xab; 32])
    }

    #[test]
    fn object_keys_follow_the_plan() {
        let upload = Uuid::nil();
        let hex = "ab".repeat(32);
        assert_eq!(
            ObjectKey::blob("files", 7, &digest()).as_str(),
            format!("files/catalogs/7/sha256/{hex}")
        );
        assert_eq!(
            ObjectKey::blob("", 7, &digest()).to_string(),
            format!("catalogs/7/sha256/{hex}")
        );
        assert_eq!(
            ObjectKey::tmp("/files/", upload).as_str(),
            format!("files/tmp/{upload}")
        );
        assert_eq!(ObjectKey::tmp("", upload).as_str(), format!("tmp/{upload}"));
        assert_eq!(ObjectKey::tmp_prefix("files"), "files/tmp/");
        assert_eq!(ObjectKey::tmp_prefix(""), "tmp/");
    }

    #[test]
    fn errors_carry_only_their_fields() {
        let too_large = AttachmentError::TooLarge { max: 12 };
        assert_eq!(too_large.to_string(), "object exceeds 12 bytes");
        assert_eq!(format!("{too_large:?}"), "TooLarge { max: 12 }");
        assert_eq!(AttachmentError::NotFound.to_string(), "object not found");
        assert_eq!(format!("{:?}", AttachmentError::NotFound), "NotFound");
        let unavailable = AttachmentError::Unavailable("timeout".to_string());
        assert_eq!(unavailable.to_string(), "object store unavailable: timeout");
        assert_eq!(format!("{unavailable:?}"), "Unavailable(\"timeout\")");
        // `from_io` drops the message, which may name a path.
        let io = std::io::Error::new(std::io::ErrorKind::PermissionDenied, "/secret/path");
        let text = AttachmentError::from_io(&io).to_string();
        assert!(!text.contains("/secret/path"), "{text}");
        assert!(text.contains("permission denied"), "{text}");
    }

    #[test]
    fn into_okf_maps_each_variant() {
        let bucket = BucketName::default_bucket();
        assert!(matches!(
            AttachmentError::TooLarge { max: 9 }.into_okf(&bucket),
            OkfError::AttachmentTooLarge { max: 9 }
        ));
        for error in [
            AttachmentError::NotFound,
            AttachmentError::Unavailable("x".to_string()),
        ] {
            match error.into_okf(&bucket) {
                OkfError::AttachmentsUnavailable { bucket: named } => assert_eq!(named, bucket),
                other => panic!("expected AttachmentsUnavailable, got {other:?}"),
            }
        }
    }

    #[test]
    fn the_hasher_counts_hashes_and_caps() {
        let mut hasher = BodyHasher::new(5);
        hasher.push(b"abc").expect("within the cap");
        hasher.push(b"de").expect("exactly at the cap");
        let (digest, size) = hasher.finish();
        assert_eq!(size, 5);
        assert_eq!(
            digest.to_string(),
            "36bbe50ed96841d10443bcb670d6554f0a34b761be67ec9c4a8ad2c0c44ca42c"
        );
        let mut hasher = BodyHasher::new(5);
        hasher.push(b"abcdef").expect_err("over the cap");
    }
}
