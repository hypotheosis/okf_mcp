//! The S3 backend: an [`AttachmentStore`] over one bucket of an S3-compatible service.
//!
//! * **Uploads stream.** [`S3Store::put_stream`](AttachmentStore::put_stream) buffers one
//!   8 MiB part plus the chunk in hand (a chunk is appended whole before the buffer is
//!   split), and the part being uploaded is held until its call returns: peak memory is
//!   about `PART_SIZE + chunk + PART_SIZE`. A body that ends inside the first part is one
//!   `PutObject`; a longer one is a multipart upload. A drop guard aborts the multipart
//!   upload on any error, on a body over the cap, and when the request future is dropped
//!   (a cancelled request). A process crash cannot abort, so
//!   [`sweep_tmp`](AttachmentStore::sweep_tmp) reclaims what is left (plan P8).
//! * **Every operation has a 30-second timeout** ([`OPERATION_TIMEOUT`]), retries included;
//!   plan P6 relies on it to bound how long a digest lock is held across an S3 call. It
//!   ends when a call returns, so it does not cover a `get_stream` body read.
//! * **Versioned buckets.** `delete_all_versions` and `sweep_tmp` list object versions and
//!   delete markers, and delete each by version id, so no version of a purged object
//!   survives.
//! * **Services without `ListObjectVersions`** (Garage) answer it `NotImplemented`. Then,
//!   and for no other answer, the objects are listed with `ListObjectsV2` and deleted
//!   without a version id, after `GetBucketVersioning` says the bucket has no versioning:
//!   on a versioned bucket such a delete only adds a marker and keeps the bytes.
//! * **Presigning.** When the row has a `public_endpoint`, a second client built for that
//!   endpoint signs the URLs, so they carry the host callers can reach.
//!
//! **Privacy.** An error's text is built from what *kind* of failure it was and the
//! service's error *code*, never from the SDK's message (which can name a key or an
//! endpoint). Nothing here logs a key, a credential or a presigned URL.
//!
//! The service must implement `ListMultipartUploads`, `DeleteObjects`, `CopyObject` and
//! either `ListObjectVersions` (MinIO, SeaweedFS) or both `ListObjectsV2` and
//! `GetBucketVersioning` (Garage).

use std::sync::Once;
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use aws_config::timeout::TimeoutConfig;
use aws_sdk_s3::config::{
    BehaviorVersion, Region, RequestChecksumCalculation, ResponseChecksumValidation,
};
use aws_sdk_s3::error::{ProvideErrorMetadata, SdkError};
use aws_sdk_s3::presigning::PresigningConfig;
use aws_sdk_s3::primitives::{ByteStream, DateTime as SdkDateTime};
use aws_sdk_s3::types::{CompletedMultipartUpload, CompletedPart, Delete, ObjectIdentifier};
use aws_sdk_s3::Client;
use bytes::{Bytes, BytesMut};
use chrono::{DateTime, Utc};
use futures_util::StreamExt;
use percent_encoding::{utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
use url::Url;

use super::{AttachmentError, AttachmentStore, BodyHasher, BodyStream, ObjectKey, TmpSweep};
use crate::attachments::buckets::{BucketBackend, BucketRow};
use crate::attachments::credentials::{AwsAccess, CredentialRef};
use crate::attachments::manifest::Digest;

/// How long any one S3 call may take, retries included.
///
/// This bounds how long a digest lock is held across a call (plan P6), and it is a
/// real limit on throughput: an 8 MiB `UploadPart` must finish, retries and all, inside
/// it (about 280 KB/s at minimum), as must `CompleteMultipartUpload` and a server-side
/// `CopyObject` of an object near the size cap. A slower link fails with
/// `Unavailable("timeout")`. The timeout ends when a call returns its response, so it
/// does not cover reading a `get_stream` body; the download path bounds that itself
/// (the transfer timeout, Task 10).
pub const OPERATION_TIMEOUT: Duration = Duration::from_secs(30);

/// The size of one multipart part. Every part but the last is exactly this long (S3's
/// minimum for a non-final part is 5 MiB).
const PART_SIZE: usize = 8 * 1024 * 1024;

/// S3's limit on the parts of one upload.
const MAX_PARTS: i32 = 10_000;

/// The most keys one `DeleteObjects` call takes.
const DELETE_BATCH: usize = 1_000;

/// The region of a bucket that names none and whose SDK configuration has none: what
/// S3-compatible servers expect.
const FALLBACK_REGION: &str = "us-east-1";

/// What a `CopyObject` source needs percent-encoded: everything but unreserved characters
/// and the path's slashes.
const COPY_SOURCE: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'/')
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~');

/// An [`AttachmentStore`] over one S3 bucket.
#[derive(Clone)]
pub struct S3Store {
    client: Client,
    /// Signs presigned URLs for `public_endpoint`; `None` when the row has none.
    presign_client: Option<Client>,
    bucket: String,
    /// `{prefix}/tmp/`, what `sweep_tmp` reclaims.
    tmp_prefix: String,
}

impl std::fmt::Debug for S3Store {
    /// Names the bucket and nothing else: the endpoint and the credentials stay out.
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(uninstrumented_fn, reason = "a Debug impl")
    )]
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("S3Store")
            .field("bucket", &self.bucket)
            .finish_non_exhaustive()
    }
}

/// What kind of failure a failed SDK call was, with the service's error code when it
/// answered. The SDK's message is dropped.
///
/// # Arguments
/// * `error` - what the SDK returned.
///
/// # Returns
/// The text.
#[cfg_attr(
    dylint_lib = "hyp_tracing",
    allow(uninstrumented_fn, reason = "maps one error to text, no I/O")
)]
fn failure<E, R>(error: &SdkError<E, R>) -> String
where
    E: ProvideErrorMetadata,
{
    match error {
        SdkError::ConstructionFailure(_) => "the request could not be built".to_string(),
        SdkError::TimeoutError(_) => "timeout".to_string(),
        SdkError::DispatchFailure(_) => "connection failed".to_string(),
        SdkError::ResponseError(_) => "malformed response".to_string(),
        SdkError::ServiceError(_) => {
            format!("service answered {}", error.code().unwrap_or("no-code"))
        }
        _ => "unknown failure".to_string(),
    }
}

/// An [`AttachmentError::Unavailable`] for a failed SDK call ([`failure`]'s text).
///
/// # Arguments
/// * `error` - what the SDK returned.
///
/// # Returns
/// The error.
#[cfg_attr(
    dylint_lib = "hyp_tracing",
    allow(uninstrumented_fn, reason = "maps one error to text, no I/O")
)]
fn unavailable<E, R>(error: &SdkError<E, R>) -> AttachmentError
where
    E: ProvideErrorMetadata,
{
    AttachmentError::Unavailable(failure(error))
}

/// Whether a failed call is the service answering with one of `codes`.
///
/// # Arguments
/// * `error` - what the SDK returned.
/// * `codes` - the service codes looked for.
///
/// # Returns
/// `true` for a service error with one of the codes.
#[cfg_attr(
    dylint_lib = "hyp_tracing",
    allow(uninstrumented_fn, reason = "inspects a value, no I/O")
)]
fn answered<E, R>(error: &SdkError<E, R>, codes: &[&str]) -> bool
where
    E: ProvideErrorMetadata,
{
    matches!(error, SdkError::ServiceError(_))
        && error.code().is_some_and(|code| codes.contains(&code))
}

/// The `DeleteObjects` entry for one key, or one version of it.
///
/// # Arguments
/// * `key` - the object's key.
/// * `version_id` - the version or delete marker; `None` deletes the object itself.
///
/// # Returns
/// The entry.
///
/// # Errors
/// [`AttachmentError::Unavailable`] when the SDK refuses to build it.
#[cfg_attr(
    dylint_lib = "hyp_tracing",
    allow(uninstrumented_fn, reason = "builds one value, no I/O")
)]
fn identifier(key: &str, version_id: Option<&str>) -> Result<ObjectIdentifier, AttachmentError> {
    ObjectIdentifier::builder()
        .key(key)
        .set_version_id(version_id.map(str::to_string))
        .build()
        .map_err(|_| AttachmentError::Unavailable("the delete could not be built".to_string()))
}

/// Whether the SDK's timestamp is before `cutoff`.
///
/// # Arguments
/// * `when` - an object's or upload's timestamp; a missing one is never old.
/// * `cutoff` - the sweep's cutoff.
///
/// # Returns
/// `true` when `when` is before `cutoff`.
#[cfg_attr(
    dylint_lib = "hyp_tracing",
    allow(uninstrumented_fn, reason = "compares two timestamps")
)]
fn older_than(when: Option<&SdkDateTime>, cutoff: DateTime<Utc>) -> bool {
    let cutoff =
        SdkDateTime::from_secs_and_nanos(cutoff.timestamp(), cutoff.timestamp_subsec_nanos());
    when.is_some_and(|when| *when < cutoff)
}

/// Aborts a multipart upload unless it is disarmed.
///
/// Rust runs a value's `Drop` when it goes out of scope, including when an `async`
/// function's future is dropped before it finishes (a cancelled request). That is the
/// hook: `drop` cannot `.await`, so it spawns the abort onto the runtime.
struct UploadGuard {
    client: Client,
    bucket: String,
    key: String,
    /// `None` once aborted or completed.
    upload_id: Option<String>,
}

impl UploadGuard {
    /// Aborts now and waits for the answer. A failure is only logged: the upload then
    /// waits for the age-based sweep.
    #[tracing::instrument(level = "debug", skip_all)]
    async fn abort(mut self) {
        if let Some(upload_id) = self.upload_id.take() {
            abort_upload(&self.client, &self.bucket, &self.key, &upload_id).await;
        }
    }

    /// The upload finished; nothing is left to abort.
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(uninstrumented_fn, reason = "clears one field")
    )]
    fn disarm(&mut self) {
        self.upload_id = None;
    }
}

impl Drop for UploadGuard {
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(uninstrumented_fn, reason = "a Drop impl that spawns the abort")
    )]
    fn drop(&mut self) {
        let Some(upload_id) = self.upload_id.take() else {
            return;
        };
        // Outside a runtime (a process shutting down) there is nobody to run the abort;
        // the age-based sweep reclaims the upload.
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let (client, bucket, key) =
                (self.client.clone(), self.bucket.clone(), self.key.clone());
            runtime.spawn(async move {
                abort_upload(&client, &bucket, &key, &upload_id).await;
            });
        }
    }
}

/// `AbortMultipartUpload`, best effort: a failure leaves the upload to the sweep.
///
/// # Arguments
/// * `client` - the S3 client.
/// * `bucket` - the bucket.
/// * `key` - the object's key.
/// * `upload_id` - the upload to abort.
#[tracing::instrument(level = "debug", skip_all)]
async fn abort_upload(client: &Client, bucket: &str, key: &str, upload_id: &str) {
    let aborted = client
        .abort_multipart_upload()
        .bucket(bucket)
        .key(key)
        .upload_id(upload_id)
        .send()
        .await;
    if let Err(error) = aborted {
        if !answered(&error, &["NoSuchUpload"]) {
            // The code only: the message can name the key.
            tracing::warn!(
                reason = %unavailable(&error),
                "an attachment multipart upload could not be aborted; the sweep will reclaim it"
            );
        }
    }
}

impl S3Store {
    /// Builds the client for one bucket row.
    ///
    /// The SDK's default chain is loaded only when the row needs it (`default-chain`,
    /// `assume-role`, or no `region`), so a bucket with an explicit region and key pair
    /// never touches the chain's discovery.
    ///
    /// # Arguments
    /// * `row` - the bucket's row (backend `s3`).
    /// * `access` - the environment and AWS clients its credentials are read with.
    ///
    /// # Returns
    /// The store.
    ///
    /// # Errors
    /// [`AttachmentError::Unavailable`] when the row is not an S3 row, its credential
    /// reference is malformed, or the credentials cannot be found (a missing variable is
    /// named; no value ever is).
    #[tracing::instrument(level = "debug", skip_all)]
    pub async fn new(row: &BucketRow, access: &AwsAccess) -> Result<Self, AttachmentError> {
        let bucket = match (row.backend, row.bucket.as_deref()) {
            (BucketBackend::S3, Some(bucket)) if !bucket.is_empty() => bucket.to_string(),
            _ => {
                return Err(AttachmentError::Unavailable(
                    "the bucket row is not an s3 bucket".to_string(),
                ))
            }
        };
        let reference = CredentialRef::parse(&row.credential)?;
        let region = match row.region.as_deref() {
            Some(region) => Region::new(region.to_string()),
            None => access
                .sdk()
                .await
                .region()
                .cloned()
                .unwrap_or_else(|| Region::new(FALLBACK_REGION)),
        };
        let mut config = aws_sdk_s3::config::Builder::new()
            .behavior_version(BehaviorVersion::latest())
            .region(region.clone())
            .force_path_style(row.force_path_style)
            .timeout_config(
                TimeoutConfig::builder()
                    .operation_timeout(OPERATION_TIMEOUT)
                    .build(),
            )
            // The SDK adds a CRC checksum to every upload by default, in a trailing
            // chunk some S3-compatible servers do not accept. Plain uploads and plain
            // downloads work everywhere.
            .request_checksum_calculation(RequestChecksumCalculation::WhenRequired)
            .response_checksum_validation(ResponseChecksumValidation::WhenRequired);
        config = match access.provider(&reference, &region).await? {
            Some(provider) => config.credentials_provider(provider),
            // `default-chain`: the chain the SDK configuration loaded.
            None => match access.sdk().await.credentials_provider() {
                Some(provider) => config.credentials_provider(provider),
                None => config,
            },
        };
        let mut main_config = config.clone();
        if let Some(endpoint) = &row.endpoint {
            main_config = main_config.endpoint_url(endpoint.to_string());
        }
        let client = Client::from_conf(main_config.build());
        let presign_client = row
            .public_endpoint
            .as_ref()
            .map(|public| Client::from_conf(config.endpoint_url(public.to_string()).build()));
        Ok(Self {
            client,
            presign_client,
            bucket,
            tmp_prefix: ObjectKey::tmp_prefix(&row.prefix),
        })
    }

    /// Starts a multipart upload and guards it.
    #[tracing::instrument(level = "debug", skip_all)]
    async fn begin_upload(&self, key: &ObjectKey) -> Result<UploadGuard, AttachmentError> {
        let started = self
            .client
            .create_multipart_upload()
            .bucket(&self.bucket)
            .key(key.as_str())
            .send()
            .await
            .map_err(|error| unavailable(&error))?;
        let upload_id = started
            .upload_id()
            .ok_or_else(|| AttachmentError::Unavailable("no upload id".to_string()))?
            .to_string();
        Ok(UploadGuard {
            client: self.client.clone(),
            bucket: self.bucket.clone(),
            key: key.as_str().to_string(),
            upload_id: Some(upload_id),
        })
    }

    /// Uploads one part, starting the multipart upload if this is the first.
    ///
    /// # Arguments
    /// * `guard` - the upload's guard; filled in by the first part.
    /// * `key` - the object's key.
    /// * `part` - the part's bytes.
    /// * `parts` - the parts uploaded so far; this one is appended.
    #[tracing::instrument(level = "debug", skip_all)]
    async fn upload_part(
        &self,
        guard: &mut Option<UploadGuard>,
        key: &ObjectKey,
        part: Bytes,
        parts: &mut Vec<CompletedPart>,
    ) -> Result<(), AttachmentError> {
        let number = i32::try_from(parts.len() + 1).unwrap_or(i32::MAX);
        if number > MAX_PARTS {
            return Err(AttachmentError::Unavailable(
                "the object needs more parts than S3 allows".to_string(),
            ));
        }
        if guard.is_none() {
            *guard = Some(self.begin_upload(key).await?);
        }
        let Some(upload_id) = guard.as_ref().and_then(|guard| guard.upload_id.as_deref()) else {
            return Err(AttachmentError::Unavailable("no upload id".to_string()));
        };
        let uploaded = self
            .client
            .upload_part()
            .bucket(&self.bucket)
            .key(key.as_str())
            .upload_id(upload_id)
            .part_number(number)
            .body(ByteStream::from(part))
            .send()
            .await
            .map_err(|error| unavailable(&error))?;
        let etag = uploaded
            .e_tag()
            .ok_or_else(|| AttachmentError::Unavailable("no part etag".to_string()))?;
        parts.push(
            CompletedPart::builder()
                .part_number(number)
                .e_tag(etag)
                .build(),
        );
        Ok(())
    }

    /// The body of `put_stream`, which cleans up after it. `guard` is the multipart upload
    /// in flight, if one started; the caller aborts it on `Err`.
    #[tracing::instrument(level = "debug", skip_all)]
    async fn put_parts(
        &self,
        key: &ObjectKey,
        mut body: BodyStream,
        max: u64,
        guard: &mut Option<UploadGuard>,
    ) -> Result<(Digest, u64), AttachmentError> {
        let mut hasher = BodyHasher::new(max);
        let mut buffer = BytesMut::new();
        let mut parts: Vec<CompletedPart> = Vec::new();
        while let Some(chunk) = body.next().await {
            let chunk = chunk.map_err(|error| AttachmentError::from_io(&error))?;
            hasher.push(&chunk)?;
            buffer.extend_from_slice(&chunk);
            // `>` not `>=`: a body of exactly one part stays a single `PutObject`, and the
            // last part is never empty.
            while buffer.len() > PART_SIZE {
                let part = buffer.split_to(PART_SIZE).freeze();
                self.upload_part(guard, key, part, &mut parts).await?;
            }
        }
        let (digest, size) = hasher.finish();
        if guard.is_none() {
            {
                // The body ended inside the first part.
                self.client
                    .put_object()
                    .bucket(&self.bucket)
                    .key(key.as_str())
                    .body(ByteStream::from(buffer.freeze()))
                    .send()
                    .await
                    .map_err(|error| unavailable(&error))?;
            }
        } else {
            {
                if !buffer.is_empty() {
                    self.upload_part(guard, key, buffer.freeze(), &mut parts)
                        .await?;
                }
                let upload_id = guard
                    .as_ref()
                    .and_then(|guard| guard.upload_id.clone())
                    .ok_or_else(|| AttachmentError::Unavailable("no upload id".to_string()))?;
                self.client
                    .complete_multipart_upload()
                    .bucket(&self.bucket)
                    .key(key.as_str())
                    .upload_id(upload_id)
                    .multipart_upload(
                        CompletedMultipartUpload::builder()
                            .set_parts(Some(parts))
                            .build(),
                    )
                    .send()
                    .await
                    .map_err(|error| unavailable(&error))?;
                if let Some(guard) = guard.as_mut() {
                    guard.disarm();
                }
            }
        }
        Ok((digest, size))
    }

    /// Deletes object versions and delete markers, `DELETE_BATCH` at a time.
    ///
    /// # Arguments
    /// * `identifiers` - `(key, version id)` of each version or marker to delete.
    ///
    /// # Errors
    /// [`AttachmentError::Unavailable`] when the call fails or the service reports a
    /// per-object error (by its code).
    #[tracing::instrument(level = "debug", skip_all)]
    async fn delete_versions(
        &self,
        identifiers: Vec<ObjectIdentifier>,
    ) -> Result<(), AttachmentError> {
        for batch in identifiers.chunks(DELETE_BATCH) {
            let delete = Delete::builder()
                .set_objects(Some(batch.to_vec()))
                .quiet(true)
                .build()
                .map_err(|_| {
                    AttachmentError::Unavailable("the delete could not be built".to_string())
                })?;
            let answer = self
                .client
                .delete_objects()
                .bucket(&self.bucket)
                .delete(delete)
                .send()
                .await
                .map_err(|error| unavailable(&error))?;
            if let Some(failed) = answer.errors().first() {
                return Err(AttachmentError::Unavailable(format!(
                    "service answered {} to a delete",
                    failed.code().unwrap_or("no-code")
                )));
            }
        }
        Ok(())
    }

    /// Lists every version and delete marker whose key starts with `prefix`, page by page,
    /// and deletes those `wanted` accepts. A service that answers the listing
    /// `NotImplemented` is handled by [`S3Store::delete_objects_where`].
    ///
    /// # Arguments
    /// * `prefix` - the key prefix to list.
    /// * `wanted` - decides from a version's key and last-modified time whether to delete
    ///   it.
    ///
    /// # Returns
    /// How many versions and markers were deleted.
    ///
    /// # Errors
    /// [`AttachmentError::Unavailable`] when a call fails, or as
    /// [`S3Store::delete_objects_where`].
    #[tracing::instrument(level = "debug", skip_all)]
    async fn delete_versions_where(
        &self,
        prefix: &str,
        wanted: impl Fn(&str, Option<&SdkDateTime>) -> bool + Send,
    ) -> Result<u64, AttachmentError> {
        let mut deleted = 0u64;
        let mut key_marker: Option<String> = None;
        let mut version_marker: Option<String> = None;
        loop {
            let listing = self
                .client
                .list_object_versions()
                .bucket(&self.bucket)
                .prefix(prefix)
                .set_key_marker(key_marker.take())
                .set_version_id_marker(version_marker.take())
                .send()
                .await;
            let page = match listing {
                Ok(page) => page,
                // This code only: any other failure says nothing about what the service has.
                Err(error) if answered(&error, &["NotImplemented"]) => {
                    return Ok(deleted + self.delete_objects_where(prefix, wanted).await?);
                }
                Err(error) => return Err(unavailable(&error)),
            };
            let mut identifiers = Vec::new();
            let listed = page
                .versions()
                .iter()
                .map(|version| (version.key(), version.version_id(), version.last_modified()))
                .chain(
                    page.delete_markers()
                        .iter()
                        .map(|marker| (marker.key(), marker.version_id(), marker.last_modified())),
                );
            for (key, version_id, modified) in listed {
                let Some(key) = key else { continue };
                if !wanted(key, modified) {
                    continue;
                }
                identifiers.push(identifier(key, version_id)?);
            }
            deleted += u64::try_from(identifiers.len()).unwrap_or(u64::MAX);
            self.delete_versions(identifiers).await?;
            if page.is_truncated() != Some(true) {
                return Ok(deleted);
            }
            key_marker = page.next_key_marker().map(str::to_string);
            version_marker = page.next_version_id_marker().map(str::to_string);
        }
    }

    /// [`S3Store::delete_versions_where`] for a service without `ListObjectVersions`:
    /// lists the objects with `ListObjectsV2` and deletes them without a version id, on a
    /// bucket without versioning only.
    ///
    /// The continuation token marks a place in key order, so deleting the keys of the
    /// pages already read skips none of those that follow.
    ///
    /// # Arguments
    /// * `prefix` - the key prefix to list.
    /// * `wanted` - decides from an object's key and last-modified time whether to delete
    ///   it.
    ///
    /// # Returns
    /// How many objects were deleted.
    ///
    /// # Errors
    /// [`AttachmentError::Unavailable`] when a call fails, when a page is truncated but
    /// has no continuation token, or as [`S3Store::require_unversioned`].
    #[tracing::instrument(level = "debug", skip_all)]
    async fn delete_objects_where(
        &self,
        prefix: &str,
        wanted: impl Fn(&str, Option<&SdkDateTime>) -> bool + Send,
    ) -> Result<u64, AttachmentError> {
        // `Once` runs its closure the first time only, for the whole process.
        static NOTED: Once = Once::new();
        self.require_unversioned().await?;
        NOTED.call_once(|| {
            tracing::warn!(
                "an attachment bucket's service has no ListObjectVersions; \
                 deleting unversioned objects instead"
            );
        });
        let mut deleted = 0u64;
        let mut token: Option<String> = None;
        loop {
            let page = self
                .client
                .list_objects_v2()
                .bucket(&self.bucket)
                .prefix(prefix)
                .set_continuation_token(token.take())
                .send()
                .await
                .map_err(|error| unavailable(&error))?;
            let mut identifiers = Vec::new();
            for object in page.contents() {
                let Some(key) = object.key() else { continue };
                if wanted(key, object.last_modified()) {
                    identifiers.push(identifier(key, None)?);
                }
            }
            deleted += u64::try_from(identifiers.len()).unwrap_or(u64::MAX);
            self.delete_versions(identifiers).await?;
            if page.is_truncated() != Some(true) {
                return Ok(deleted);
            }
            // Without a token the next call would start over and could loop for ever.
            let next = page.next_continuation_token().ok_or_else(|| {
                AttachmentError::Unavailable("the listing has no continuation token".to_string())
            })?;
            token = Some(next.to_string());
        }
    }

    /// Refuses unless `GetBucketVersioning` answers that the bucket has no versioning.
    ///
    /// A delete without a version id on a versioned bucket (`Enabled`, or `Suspended`,
    /// which keeps the older versions) adds a marker or removes one version and leaves
    /// bytes, while a purge would report success. An error, `NotImplemented` included, is
    /// refused too: it does not show that the bucket keeps no versions, and a failed purge
    /// can be run again while a false success cannot be noticed. Garage answers with no
    /// status.
    ///
    /// # Errors
    /// [`AttachmentError::Unavailable`] when the call fails or the bucket has a
    /// versioning status.
    #[tracing::instrument(level = "debug", skip_all)]
    async fn require_unversioned(&self) -> Result<(), AttachmentError> {
        let versioning = self
            .client
            .get_bucket_versioning()
            .bucket(&self.bucket)
            .send()
            .await
            .map_err(|error| {
                AttachmentError::Unavailable(format!(
                    "cannot tell whether the bucket keeps versions: {}",
                    failure(&error)
                ))
            })?;
        if versioning.status().is_some() {
            return Err(AttachmentError::Unavailable(
                "the bucket has versioning, and the service cannot list versions".to_string(),
            ));
        }
        Ok(())
    }

    /// Aborts every incomplete multipart upload under `prefix` that started before
    /// `cutoff`.
    ///
    /// The listing is not narrowed by `prefix` on the server: MinIO answers a
    /// `ListMultipartUploads` prefix only for an exact object key, so a prefix such as
    /// `files/tmp/` would find nothing. The keys are filtered here instead. The bucket
    /// holds attachments only, so it has few open uploads.
    ///
    /// # Returns
    /// How many uploads were aborted.
    ///
    /// # Errors
    /// [`AttachmentError::Unavailable`] when a call fails.
    #[tracing::instrument(level = "debug", skip_all)]
    async fn abort_uploads_before(
        &self,
        prefix: &str,
        cutoff: DateTime<Utc>,
    ) -> Result<u64, AttachmentError> {
        let mut aborted = 0u64;
        let mut key_marker: Option<String> = None;
        let mut upload_marker: Option<String> = None;
        loop {
            let page = self
                .client
                .list_multipart_uploads()
                .bucket(&self.bucket)
                .set_key_marker(key_marker.take())
                .set_upload_id_marker(upload_marker.take())
                .send()
                .await
                .map_err(|error| unavailable(&error))?;
            for upload in page.uploads() {
                let (Some(key), Some(upload_id)) = (upload.key(), upload.upload_id()) else {
                    continue;
                };
                if !key.starts_with(prefix) || !older_than(upload.initiated(), cutoff) {
                    continue;
                }
                match self
                    .client
                    .abort_multipart_upload()
                    .bucket(&self.bucket)
                    .key(key)
                    .upload_id(upload_id)
                    .send()
                    .await
                {
                    Ok(_) => aborted += 1,
                    // Another sweeper or a completing upload got there first.
                    Err(error) if answered(&error, &["NoSuchUpload"]) => {}
                    Err(error) => return Err(unavailable(&error)),
                }
            }
            if page.is_truncated() != Some(true) {
                return Ok(aborted);
            }
            key_marker = page.next_key_marker().map(str::to_string);
            upload_marker = page.next_upload_id_marker().map(str::to_string);
        }
    }
}

#[async_trait]
impl AttachmentStore for S3Store {
    #[tracing::instrument(level = "debug", skip_all)]
    async fn put_stream(
        &self,
        key: &ObjectKey,
        body: BodyStream,
        max: u64,
    ) -> Result<(Digest, u64), AttachmentError> {
        // `guard` lives in this frame: if the request future is dropped while a part is in
        // flight, dropping `guard` spawns the abort. On an ordinary error it is aborted
        // here and awaited. If `CompleteMultipartUpload` itself fails, the abort cannot
        // undo a completion that the service finished after our timeout; the key is
        // normally a `tmp/` key, which `sweep_tmp` reclaims.
        let mut guard: Option<UploadGuard> = None;
        match self.put_parts(key, body, max, &mut guard).await {
            Ok(done) => Ok(done),
            Err(error) => {
                if let Some(guard) = guard.take() {
                    guard.abort().await;
                }
                Err(error)
            }
        }
    }

    #[tracing::instrument(level = "debug", skip_all)]
    async fn promote(&self, from: &ObjectKey, to: &ObjectKey) -> Result<(), AttachmentError> {
        if self.head(to).await?.is_some() {
            return Ok(());
        }
        // `CopyObject` is one atomic server-side copy (a single call handles up to 5 GiB,
        // far above the attachment size cap), so the target is never partial.
        let source = format!(
            "{}/{}",
            self.bucket,
            utf8_percent_encode(from.as_str(), COPY_SOURCE)
        );
        match self
            .client
            .copy_object()
            .bucket(&self.bucket)
            .key(to.as_str())
            .copy_source(source)
            .send()
            .await
        {
            Ok(_) => Ok(()),
            Err(error) if answered(&error, &["NoSuchKey", "NotFound"]) => {
                Err(AttachmentError::NotFound)
            }
            Err(error) => Err(unavailable(&error)),
        }
    }

    #[tracing::instrument(level = "debug", skip_all)]
    async fn head(&self, key: &ObjectKey) -> Result<Option<u64>, AttachmentError> {
        match self
            .client
            .head_object()
            .bucket(&self.bucket)
            .key(key.as_str())
            .send()
            .await
        {
            Ok(head) => Ok(Some(
                u64::try_from(head.content_length().unwrap_or(0)).unwrap_or(0),
            )),
            // `HeadObject` has no body, so a 404 carries the code `NotFound`.
            Err(error) if answered(&error, &["NotFound", "NoSuchKey"]) => Ok(None),
            Err(error) => Err(unavailable(&error)),
        }
    }

    #[tracing::instrument(level = "debug", skip_all)]
    async fn get_stream(&self, key: &ObjectKey) -> Result<BodyStream, AttachmentError> {
        let object = match self
            .client
            .get_object()
            .bucket(&self.bucket)
            .key(key.as_str())
            .send()
            .await
        {
            Ok(object) => object,
            Err(error) if answered(&error, &["NoSuchKey", "NotFound"]) => {
                return Err(AttachmentError::NotFound)
            }
            Err(error) => return Err(unavailable(&error)),
        };
        // `unfold` turns "read the next chunk from this state" into a `Stream`. The state
        // becomes `None` after an error so the stream ends there.
        let stream = futures_util::stream::unfold(Some(object.body), |state| async move {
            let mut body = state?;
            match body.try_next().await {
                Ok(Some(chunk)) => Some((Ok(chunk), Some(body))),
                Ok(None) => None,
                // The SDK's message can name the endpoint; a fixed phrase replaces it.
                Err(_) => Some((Err(std::io::Error::other("object body read failed")), None)),
            }
        });
        Ok(Box::pin(stream))
    }

    #[tracing::instrument(level = "debug", skip_all)]
    async fn delete_all_versions(&self, key: &ObjectKey) -> Result<(), AttachmentError> {
        // The key is the listing's prefix, so a key that is a prefix of another (`a` and
        // `ab`) also lists the other's versions; the filter keeps the exact key.
        let exact = key.as_str();
        self.delete_versions_where(exact, |listed, _| listed == exact)
            .await
            .map(|_| ())
    }

    #[tracing::instrument(level = "debug", skip_all)]
    async fn presign_get(
        &self,
        key: &ObjectKey,
        signed_at: DateTime<Utc>,
        ttl: Duration,
        disposition: &str,
    ) -> Result<Option<Url>, AttachmentError> {
        let client = self.presign_client.as_ref().unwrap_or(&self.client);
        // `start_time` is the signing time (`X-Amz-Date`, whole seconds), so the URL
        // expires at `signed_at + ttl`, not at the SDK's own now plus `ttl`.
        let config = PresigningConfig::builder()
            .start_time(SystemTime::from(signed_at))
            .expires_in(ttl)
            .build()
            .map_err(|_| {
                AttachmentError::Unavailable("the presigning time is invalid".to_string())
            })?;
        let request = client
            .get_object()
            .bucket(&self.bucket)
            .key(key.as_str())
            .response_content_disposition(disposition)
            .presigned(config)
            .await
            .map_err(|error| unavailable(&error))?;
        Url::parse(request.uri())
            .map(Some)
            .map_err(|_| AttachmentError::Unavailable("the presigned url is malformed".to_string()))
    }

    #[tracing::instrument(level = "debug", skip_all)]
    async fn sweep_tmp(&self, older_than_time: DateTime<Utc>) -> Result<TmpSweep, AttachmentError> {
        let versions_deleted = self
            .delete_versions_where(&self.tmp_prefix, |_, modified| {
                older_than(modified, older_than_time)
            })
            .await?;
        let uploads_aborted = self
            .abort_uploads_before(&self.tmp_prefix, older_than_time)
            .await?;
        Ok(TmpSweep {
            versions_deleted,
            uploads_aborted,
        })
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::Arc;

    use aws_sdk_s3::types::{BucketVersioningStatus, VersioningConfiguration};
    use tokio::sync::OnceCell;
    use uuid::Uuid;

    use super::*;
    use crate::attachments::buckets::{BucketName, DownloadMode};
    use crate::attachments::store::conformance::{chunked, read_all, sha256, Fixture};
    use crate::stores::LazySdk;
    use crate::telemetry::subscriber::capture::Capture;

    /// The test server's buckets: versioning off, and versioning on.
    const PLAIN_BUCKET: &str = "test-bucket";
    const VERSIONED_BUCKET: &str = "test-bucket-versioned";

    /// Where the test server is, from the variables `scripts/test-s3.sh` exports.
    struct Server {
        endpoint: Url,
    }

    /// The test server, or `None` (after saying why) when the variables are unset.
    fn server() -> Option<Server> {
        let endpoint = std::env::var("TEST_S3_ENDPOINT")
            .ok()
            .and_then(|text| text.parse().ok());
        let keys = ["TEST_S3_ACCESS_KEY_ID", "TEST_S3_SECRET_ACCESS_KEY"]
            .iter()
            .all(|name| std::env::var(name).is_ok());
        match endpoint {
            Some(endpoint) if keys => Some(Server { endpoint }),
            _ => {
                eprintln!(
                    "skipping an S3 test: TEST_S3_ENDPOINT, TEST_S3_ACCESS_KEY_ID and \
                     TEST_S3_SECRET_ACCESS_KEY are not all set (`just test` and \
                     `scripts/test-s3.sh run` set them)"
                );
                None
            }
        }
    }

    /// An access that reads the real environment.
    fn real_access() -> AwsAccess {
        AwsAccess::aws(Arc::new(|name| std::env::var(name).ok()))
    }

    /// A row for `bucket` on `endpoint`, reading `TEST_S3_ACCESS_KEY_ID` and
    /// `TEST_S3_SECRET_ACCESS_KEY` (`env:TEST_S3`).
    fn row(bucket: &str, endpoint: Option<Url>, prefix: &str) -> BucketRow {
        BucketRow {
            name: BucketName::default_bucket(),
            backend: BucketBackend::S3,
            bucket: Some(bucket.to_string()),
            region: Some("us-east-1".to_string()),
            endpoint,
            public_endpoint: None,
            force_path_style: true,
            root: None,
            download: DownloadMode::Presign,
            prefix: prefix.to_string(),
            credential: "env:TEST_S3".to_string(),
        }
    }

    /// Creates the two test buckets (and turns versioning on for one) once per process.
    /// Another test process may be doing the same, so every step tolerates "exists".
    async fn ensure_buckets(server: &Server) {
        static READY: OnceCell<()> = OnceCell::const_new();
        READY
            .get_or_init(|| async {
                let admin = S3Store::new(
                    &row(PLAIN_BUCKET, Some(server.endpoint.clone()), ""),
                    &real_access(),
                )
                .await
                .expect("builds the admin client");
                for bucket in [PLAIN_BUCKET, VERSIONED_BUCKET] {
                    // An error here is "already exists" or a race with another process; the
                    // `head_bucket` below says whether the bucket is usable.
                    let _ = admin.client.create_bucket().bucket(bucket).send().await;
                    admin
                        .client
                        .head_bucket()
                        .bucket(bucket)
                        .send()
                        .await
                        .expect("the test bucket exists");
                }
                admin
                    .client
                    .put_bucket_versioning()
                    .bucket(VERSIONED_BUCKET)
                    .versioning_configuration(
                        VersioningConfiguration::builder()
                            .status(BucketVersioningStatus::Enabled)
                            .build(),
                    )
                    .send()
                    .await
                    .expect("enables versioning");
            })
            .await;
    }

    /// A store on one of the test buckets under a key prefix of its own, so tests never
    /// meet (and a `sweep_tmp` only sees its own `tmp/`). `None` without a server.
    async fn live_store(bucket: &str) -> Option<(S3Store, String)> {
        let server = server()?;
        ensure_buckets(&server).await;
        let prefix = format!("t-{}", Uuid::new_v4());
        let store = S3Store::new(&row(bucket, Some(server.endpoint), &prefix), &real_access())
            .await
            .expect("builds the store");
        Some((store, prefix))
    }

    async fn live_fixture(bucket: &str) -> Option<Fixture> {
        let (store, prefix) = live_store(bucket).await?;
        Some(Fixture::new(store, &prefix))
    }

    /// The versioned test bucket as a bucket row under `prefix`, for tests
    /// of other modules that run against a real S3 server. `None` (after
    /// saying why) without one.
    pub(crate) async fn versioned_row(prefix: &str) -> Option<BucketRow> {
        let server = server()?;
        ensure_buckets(&server).await;
        Some(row(VERSIONED_BUCKET, Some(server.endpoint), prefix))
    }

    /// Every object version and delete marker under `prefix` whose key is in
    /// `tmp/`: what a versioned bucket keeps after a plain delete.
    pub(crate) async fn tmp_versions(prefix: &str) -> Vec<String> {
        let server = server().expect("a test server");
        let store = S3Store::new(
            &row(VERSIONED_BUCKET, Some(server.endpoint), prefix),
            &real_access(),
        )
        .await
        .expect("builds the store");
        let listed = store
            .client
            .list_object_versions()
            .bucket(&store.bucket)
            .prefix(prefix)
            .send()
            .await
            .expect("lists versions");
        let versions = listed.versions().iter().filter_map(|v| v.key());
        let markers = listed.delete_markers().iter().filter_map(|m| m.key());
        versions
            .chain(markers)
            .filter(|key| key.contains("/tmp/"))
            .map(str::to_string)
            .collect()
    }

    mod unversioned {
        use super::*;

        crate::attachment_store_conformance!(async { live_fixture(PLAIN_BUCKET).await });
    }

    mod versioned {
        use super::*;

        crate::attachment_store_conformance!(async { live_fixture(VERSIONED_BUCKET).await });
    }

    /// How many multipart uploads under the store's prefix are still open (filtered here,
    /// as `abort_uploads_before` does, because MinIO ignores a partial prefix).
    async fn open_uploads(store: &S3Store, prefix: &str) -> usize {
        store
            .client
            .list_multipart_uploads()
            .bucket(&store.bucket)
            .send()
            .await
            .expect("lists uploads")
            .uploads()
            .iter()
            .filter(|upload| upload.key().is_some_and(|key| key.starts_with(prefix)))
            .count()
    }

    /// `size` bytes of a repeating pattern.
    fn pattern(size: usize) -> Vec<u8> {
        (0..size).map(|n| (n % 253) as u8).collect()
    }

    #[tokio::test]
    async fn a_multipart_upload_round_trips_across_parts() {
        let Some((store, prefix)) = live_store(PLAIN_BUCKET).await else {
            return;
        };
        // 20 MiB: two full parts and a 4 MiB tail.
        let data = pattern(20 * 1024 * 1024);
        let key = ObjectKey::tmp(&prefix, Uuid::new_v4());
        let (digest, size) = store
            .put_stream(&key, chunked(&data, 1024 * 1024), u64::MAX)
            .await
            .expect("puts");
        assert_eq!(digest, sha256(&data));
        assert_eq!(size, data.len() as u64);
        assert_eq!(
            store.head(&key).await.expect("heads"),
            Some(data.len() as u64)
        );
        assert!(read_all(&store, &key).await.expect("reads") == data);
        assert_eq!(open_uploads(&store, &prefix).await, 0);
    }

    #[tokio::test]
    async fn a_body_over_max_after_the_first_part_aborts_the_multipart_upload() {
        let Some((store, prefix)) = live_store(PLAIN_BUCKET).await else {
            return;
        };
        let data = pattern(10 * 1024 * 1024);
        let key = ObjectKey::tmp(&prefix, Uuid::new_v4());
        // One byte over the cap, after the first 8 MiB part has been sent.
        let error = store
            .put_stream(&key, chunked(&data, 1024 * 1024), data.len() as u64 - 1)
            .await
            .expect_err("over the cap");
        assert!(
            matches!(error, AttachmentError::TooLarge { .. }),
            "{error:?}"
        );
        assert_eq!(store.head(&key).await.expect("heads"), None);
        assert_eq!(open_uploads(&store, &prefix).await, 0);
    }

    #[tokio::test]
    async fn a_cancelled_upload_aborts_its_multipart_upload() {
        let Some((store, prefix)) = live_store(PLAIN_BUCKET).await else {
            return;
        };
        let key = ObjectKey::tmp(&prefix, Uuid::new_v4());
        // 9 MiB, then a body that never ends: the first part goes up and the request hangs.
        let first = Bytes::from(pattern(9 * 1024 * 1024));
        let body: BodyStream = Box::pin(
            futures_util::stream::iter([Ok(first)]).chain(futures_util::stream::pending()),
        );
        let put = store.put_stream(&key, body, u64::MAX);
        let watch = async {
            // Wait until the multipart upload exists, then give up on the request.
            for _ in 0..200 {
                if open_uploads(&store, &prefix).await > 0 {
                    return true;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            false
        };
        let started = tokio::select! {
            _ = put => panic!("the body never ends"),
            started = watch => started,
        };
        // `select!` dropped the request future; its guard spawns the abort.
        assert!(started, "the multipart upload never started");
        let mut waited = 0;
        while open_uploads(&store, &prefix).await > 0 {
            assert!(waited < 100, "the dropped upload was never aborted");
            waited += 1;
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(store.head(&key).await.expect("heads"), None);
    }

    #[tokio::test]
    async fn an_upload_interrupted_before_complete_is_reclaimed_by_sweep_tmp() {
        let Some((store, prefix)) = live_store(PLAIN_BUCKET).await else {
            return;
        };
        let key = ObjectKey::tmp(&prefix, Uuid::new_v4());
        // A real multipart upload with two parts, then the "process" vanishes: nothing
        // completes or aborts it.
        let started = store
            .client
            .create_multipart_upload()
            .bucket(&store.bucket)
            .key(key.as_str())
            .send()
            .await
            .expect("starts");
        let upload_id = started.upload_id().expect("an upload id").to_string();
        for number in 1..=2 {
            store
                .client
                .upload_part()
                .bucket(&store.bucket)
                .key(key.as_str())
                .upload_id(&upload_id)
                .part_number(number)
                .body(ByteStream::from(Bytes::from_static(b"part")))
                .send()
                .await
                .expect("uploads a part");
        }
        assert_eq!(open_uploads(&store, &prefix).await, 1);
        let swept = store
            .sweep_tmp(Utc::now() + chrono::Duration::hours(1))
            .await
            .expect("sweeps");
        assert_eq!(swept.uploads_aborted, 1);
        assert_eq!(open_uploads(&store, &prefix).await, 0);
    }

    #[tokio::test]
    async fn presigned_get_downloads_with_attachment_disposition() {
        let Some((store, prefix)) = live_store(PLAIN_BUCKET).await else {
            return;
        };
        let key = ObjectKey::tmp(&prefix, Uuid::new_v4());
        store
            .put_stream(&key, chunked(b"hello attachment", 4), 100)
            .await
            .expect("puts");
        let disposition = "attachment; filename=\"notes.txt\"";
        let url = store
            .presign_get(&key, Utc::now(), Duration::from_secs(60), disposition)
            .await
            .expect("presigns")
            .expect("S3 can presign");
        let answer = reqwest::get(url).await.expect("fetches");
        assert_eq!(answer.status(), 200);
        assert_eq!(
            answer
                .headers()
                .get("content-disposition")
                .and_then(|value| value.to_str().ok()),
            Some(disposition)
        );
        assert_eq!(answer.bytes().await.expect("body"), "hello attachment");
    }

    /// A store that never needs a server: static credentials, an unreachable endpoint.
    async fn offline_store(public_endpoint: Option<&str>) -> S3Store {
        let access = AwsAccess::new(
            Arc::new(|name| match name {
                "OFFLINE_ACCESS_KEY_ID" => Some("offline-key-id".to_string()),
                "OFFLINE_SECRET_ACCESS_KEY" => Some("offline-secret-key".to_string()),
                _ => None,
            }),
            crate::stores::aws_secret_reader(Arc::new(LazySdk::default())),
            Arc::new(LazySdk::default()),
        );
        let mut offline = row(
            "test-bucket",
            Some("http://127.0.0.1:9".parse().expect("url")),
            "files",
        );
        offline.credential = "env:OFFLINE".to_string();
        offline.public_endpoint = public_endpoint.map(|text| text.parse().expect("url"));
        S3Store::new(&offline, &access).await.expect("builds")
    }

    #[tokio::test]
    async fn public_endpoint_is_the_presigned_host() {
        let store = offline_store(Some("https://files.example.com")).await;
        let key = ObjectKey::tmp("files", Uuid::nil());
        // Signed as of a time in the past, as a download signs as of the moment
        // it read the blob row (issue #1504).
        let signed_at = Utc::now() - chrono::Duration::seconds(90);
        let url = store
            .presign_get(
                &key,
                signed_at,
                Duration::from_secs(60),
                "attachment; filename=\"a.txt\"",
            )
            .await
            .expect("presigns")
            .expect("S3 can presign");
        assert_eq!(url.scheme(), "https");
        assert_eq!(url.host_str(), Some("files.example.com"));
        assert!(
            url.path().starts_with("/test-bucket/files/tmp/"),
            "{}",
            url.path()
        );
        let query = url.query().unwrap_or_default();
        assert!(query.contains("X-Amz-Signature="), "{query}");
        assert!(query.contains("response-content-disposition="), "{query}");
        // The URL is signed as of `signed_at`, so it expires 60 s after it.
        let stamp = signed_at.format("%Y%m%dT%H%M%SZ").to_string();
        assert!(query.contains(&format!("X-Amz-Date={stamp}")), "{query}");
        assert!(query.contains("X-Amz-Expires=60"), "{query}");
        // Without a public endpoint the URL carries the service's own host.
        let plain = offline_store(None).await;
        let url = plain
            .presign_get(&key, Utc::now(), Duration::from_secs(60), "attachment")
            .await
            .expect("presigns")
            .expect("S3 can presign");
        assert_eq!(url.host_str(), Some("127.0.0.1"));
    }

    #[tokio::test]
    async fn versioned_bucket_delete_all_versions_leaves_no_version() {
        let Some((store, prefix)) = live_store(VERSIONED_BUCKET).await else {
            return;
        };
        let key = ObjectKey::tmp(&prefix, Uuid::new_v4());
        for data in [&b"one"[..], &b"two"[..], &b"three"[..]] {
            store
                .put_stream(&key, chunked(data, 2), 100)
                .await
                .expect("puts");
        }
        // A plain delete adds a marker and leaves every version: three versions + a marker.
        store
            .client
            .delete_object()
            .bucket(&store.bucket)
            .key(key.as_str())
            .send()
            .await
            .expect("adds a delete marker");
        let before = store
            .client
            .list_object_versions()
            .bucket(&store.bucket)
            .prefix(key.as_str())
            .send()
            .await
            .expect("lists");
        assert_eq!(before.versions().len(), 3);
        assert_eq!(before.delete_markers().len(), 1);

        store.delete_all_versions(&key).await.expect("deletes");
        let after = store
            .client
            .list_object_versions()
            .bucket(&store.bucket)
            .prefix(key.as_str())
            .send()
            .await
            .expect("lists");
        assert!(after.versions().is_empty(), "{:?}", after.versions());
        assert!(after.delete_markers().is_empty());
    }

    #[tokio::test]
    async fn errors_and_debug_output_carry_no_credential_or_endpoint() {
        let capture = Capture::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(capture.clone())
            .with_ansi(false)
            // Only this crate's events: the SDK's own TRACE output names the access key id
            // while signing, which this test does not judge.
            .with_env_filter("okf_mcp=trace")
            .finish();
        let guard = crate::test_tracing::set_default(subscriber);
        // Nothing listens on the discard port, so every call fails to connect.
        let store = offline_store(None).await;
        let key = ObjectKey::tmp("files", Uuid::nil());
        let mut shown = format!("{store:?}");
        let failures = [
            store.head(&key).await.err(),
            store.put_stream(&key, chunked(b"x", 1), 10).await.err(),
            store
                .presign_get(&key, Utc::now(), Duration::ZERO, "attachment")
                .await
                .err(),
        ];
        for error in failures.into_iter().flatten() {
            let converted = error.into_okf(&BucketName::default_bucket());
            shown.push_str(&format!(" {converted} {converted:?}"));
        }
        drop(guard);
        shown.push_str(&capture.text());
        for forbidden in ["offline-key-id", "offline-secret-key", "127.0.0.1"] {
            assert!(
                !shown.contains(forbidden),
                "{forbidden} leaked into: {shown}"
            );
        }
    }

    #[test]
    fn sdk_failures_name_a_kind_or_a_code_and_nothing_else() {
        let timeout: SdkError<aws_sdk_s3::operation::head_object::HeadObjectError> =
            SdkError::timeout_error("https://secret.example.internal/key");
        let text = unavailable(&timeout).to_string();
        assert!(
            text.contains("timeout") && !text.contains("secret.example"),
            "{text}"
        );
    }

    #[test]
    fn copy_sources_are_percent_encoded_but_keep_their_slashes() {
        let encoded =
            utf8_percent_encode("pre fix/catalogs/1/sha256/ab+c", COPY_SOURCE).to_string();
        assert_eq!(encoded, "pre%20fix/catalogs/1/sha256/ab%2Bc");
    }

    #[tokio::test]
    async fn a_row_that_is_not_an_s3_bucket_is_refused() {
        let mut filesystem = row("test-bucket", None, "");
        filesystem.backend = BucketBackend::Filesystem;
        filesystem.bucket = None;
        let error = S3Store::new(&filesystem, &real_access())
            .await
            .expect_err("refused");
        assert!(matches!(error, AttachmentError::Unavailable(_)));
        let mut bad = row("test-bucket", None, "");
        bad.credential = "iam:nope".to_string();
        assert!(S3Store::new(&bad, &real_access()).await.is_err());
    }
}

#[cfg(test)]
mod fallback_tests;
