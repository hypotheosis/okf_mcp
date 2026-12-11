//! An in-memory [`AttachmentStore`], a fake for tests.
//!
//! It is not behind `#[cfg(test)]` so integration tests can use it, and it holds whole
//! objects in memory, so it is not for production. A list per key models object versions:
//! every `put_stream` to a key adds one, and only `delete_all_versions` removes them.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{PoisonError, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use chrono::{DateTime, Utc};
use futures_util::StreamExt;
use url::Url;

use super::{
    body_from_bytes, AttachmentError, AttachmentStore, BodyHasher, BodyStream, ObjectKey, TmpSweep,
};
use crate::attachments::manifest::Digest;

/// One stored version of an object.
#[derive(Debug, Clone)]
struct Version {
    bytes: Bytes,
    created: DateTime<Utc>,
}

/// An [`AttachmentStore`] kept in a `HashMap`.
#[derive(Debug)]
pub struct MemoryStore {
    /// `{prefix}/tmp/`, what `sweep_tmp` removes.
    tmp_prefix: String,
    /// Key to versions, oldest first. A `std` lock is enough: it is never held across an
    /// `.await`.
    objects: RwLock<HashMap<String, Vec<Version>>>,
    /// How many of the next calls fail, set by [`MemoryStore::fail_next`].
    failures: AtomicU32,
}

impl Default for MemoryStore {
    /// An empty store with no key prefix, the same as `MemoryStore::new("")`.
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(uninstrumented_fn, reason = "one-line constructor")
    )]
    fn default() -> Self {
        Self::new("")
    }
}

impl MemoryStore {
    /// An empty store for a bucket whose keys start with `prefix`.
    ///
    /// # Arguments
    /// * `prefix` - the bucket's key prefix (may be empty); `sweep_tmp` reclaims
    ///   `{prefix}/tmp/`.
    ///
    /// # Returns
    /// The store.
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(uninstrumented_fn, reason = "one-line constructor")
    )]
    pub fn new(prefix: &str) -> Self {
        Self {
            tmp_prefix: ObjectKey::tmp_prefix(prefix),
            objects: RwLock::default(),
            failures: AtomicU32::new(0),
        }
    }

    /// Makes the next `calls` store calls fail with [`AttachmentError::Unavailable`], for
    /// outage tests.
    ///
    /// # Arguments
    /// * `calls` - how many calls to fail.
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(uninstrumented_fn, reason = "test switch: one atomic store")
    )]
    pub fn fail_next(&self, calls: u32) {
        self.failures.store(calls, Ordering::SeqCst);
    }

    /// Consumes one pending failure, if any.
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(uninstrumented_fn, reason = "one atomic update")
    )]
    fn check_outage(&self) -> Result<(), AttachmentError> {
        // `try_update` retries a compare-and-swap loop: it subtracts one unless the
        // count is already zero (`checked_sub` gives `None`, which stops the update).
        self.failures
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                left.checked_sub(1)
            })
            .map_or(Ok(()), |_| {
                Err(AttachmentError::Unavailable("injected outage".to_string()))
            })
    }
}

#[async_trait]
impl AttachmentStore for MemoryStore {
    #[tracing::instrument(level = "debug", skip_all)]
    async fn put_stream(
        &self,
        key: &ObjectKey,
        mut body: BodyStream,
        max: u64,
    ) -> Result<(Digest, u64), AttachmentError> {
        self.check_outage()?;
        let mut hasher = BodyHasher::new(max);
        let mut data = Vec::new();
        while let Some(chunk) = body.next().await {
            let chunk = chunk.map_err(|error| AttachmentError::from_io(&error))?;
            hasher.push(&chunk)?;
            data.extend_from_slice(&chunk);
        }
        self.objects
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(key.as_str().to_string())
            .or_default()
            .push(Version {
                bytes: Bytes::from(data),
                created: Utc::now(),
            });
        Ok(hasher.finish())
    }

    #[tracing::instrument(level = "debug", skip_all)]
    async fn promote(&self, from: &ObjectKey, to: &ObjectKey) -> Result<(), AttachmentError> {
        self.check_outage()?;
        // One write lock covers the check and the insert, so promoting is atomic.
        let mut objects = self.objects.write().unwrap_or_else(PoisonError::into_inner);
        if objects.contains_key(to.as_str()) {
            return Ok(());
        }
        let latest = objects
            .get(from.as_str())
            .and_then(|versions| versions.last())
            .cloned()
            .ok_or(AttachmentError::NotFound)?;
        objects.insert(to.as_str().to_string(), vec![latest]);
        Ok(())
    }

    #[tracing::instrument(level = "debug", skip_all)]
    async fn head(&self, key: &ObjectKey) -> Result<Option<u64>, AttachmentError> {
        self.check_outage()?;
        let objects = self.objects.read().unwrap_or_else(PoisonError::into_inner);
        Ok(objects
            .get(key.as_str())
            .and_then(|versions| versions.last())
            .map(|version| u64::try_from(version.bytes.len()).unwrap_or(u64::MAX)))
    }

    #[tracing::instrument(level = "debug", skip_all)]
    async fn get_stream(&self, key: &ObjectKey) -> Result<BodyStream, AttachmentError> {
        self.check_outage()?;
        let objects = self.objects.read().unwrap_or_else(PoisonError::into_inner);
        let version = objects
            .get(key.as_str())
            .and_then(|versions| versions.last())
            .ok_or(AttachmentError::NotFound)?;
        Ok(body_from_bytes(version.bytes.clone()))
    }

    #[tracing::instrument(level = "debug", skip_all)]
    async fn delete_all_versions(&self, key: &ObjectKey) -> Result<(), AttachmentError> {
        self.check_outage()?;
        self.objects
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(key.as_str());
        Ok(())
    }

    #[tracing::instrument(level = "debug", skip_all)]
    async fn presign_get(
        &self,
        key: &ObjectKey,
        signed_at: DateTime<Utc>,
        ttl: Duration,
        _disposition: &str,
    ) -> Result<Option<Url>, AttachmentError> {
        self.check_outage()?;
        // The expiry in whole seconds since the epoch, as S3's `X-Amz-Date` plus
        // `X-Amz-Expires` gives it, so tests can read when the URL stops working.
        let expires = signed_at
            .timestamp()
            .saturating_add(i64::try_from(ttl.as_secs()).unwrap_or(i64::MAX));
        Url::parse(&format!(
            "https://memory.example.com/{key}?expires={expires}&sig=test"
        ))
        .map(Some)
        .map_err(|_| AttachmentError::Unavailable("invalid key".to_string()))
    }

    #[tracing::instrument(level = "debug", skip_all)]
    async fn sweep_tmp(&self, older_than: DateTime<Utc>) -> Result<TmpSweep, AttachmentError> {
        self.check_outage()?;
        let mut objects = self.objects.write().unwrap_or_else(PoisonError::into_inner);
        let mut versions_deleted = 0u64;
        for (key, versions) in objects.iter_mut() {
            if !key.starts_with(&self.tmp_prefix) {
                continue;
            }
            let before = versions.len();
            versions.retain(|version| version.created >= older_than);
            versions_deleted += u64::try_from(before - versions.len()).unwrap_or(u64::MAX);
        }
        objects.retain(|_, versions| !versions.is_empty());
        Ok(TmpSweep {
            versions_deleted,
            uploads_aborted: 0,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::attachments::store::conformance::Fixture;

    crate::attachment_store_conformance!(async {
        Fixture::new(MemoryStore::new("bucket-prefix"), "bucket-prefix")
    });

    #[tokio::test]
    async fn presign_names_the_memory_host() {
        let store = MemoryStore::new("");
        let key = ObjectKey::tmp("", uuid::Uuid::nil());
        let url = store
            .presign_get(
                &key,
                DateTime::from_timestamp(1_800_000_000, 0).expect("a time"),
                Duration::from_secs(60),
                "attachment",
            )
            .await
            .expect("presigns")
            .expect("memory presigns");
        assert_eq!(
            url.as_str(),
            format!(
                "https://memory.example.com/tmp/{}?expires=1800000060&sig=test",
                uuid::Uuid::nil()
            )
        );
    }

    #[tokio::test]
    async fn sweeping_a_default_store_keeps_content_objects() {
        let store = MemoryStore::default();
        let tmp = ObjectKey::tmp("", uuid::Uuid::nil());
        let (digest, _) = store
            .put_stream(&tmp, body_from_bytes(Bytes::from_static(b"bytes")), 100)
            .await
            .expect("puts");
        let blob = ObjectKey::blob("", 1, &digest);
        store.promote(&tmp, &blob).await.expect("promotes");
        let swept = store
            .sweep_tmp(Utc::now() + chrono::Duration::hours(1))
            .await
            .expect("sweeps");
        assert_eq!(swept.versions_deleted, 1, "only the tmp object goes");
        assert_eq!(store.head(&blob).await.expect("heads"), Some(5));
        assert_eq!(store.head(&tmp).await.expect("heads"), None);
    }

    #[tokio::test]
    async fn fail_next_fails_that_many_calls_then_recovers() {
        let store = MemoryStore::new("");
        let key = ObjectKey::tmp("", uuid::Uuid::nil());
        store.fail_next(2);
        assert!(matches!(
            store.head(&key).await,
            Err(AttachmentError::Unavailable(_))
        ));
        assert!(matches!(
            store.get_stream(&key).await,
            Err(AttachmentError::Unavailable(_))
        ));
        assert_eq!(store.head(&key).await.expect("recovered"), None);
    }

    #[tokio::test]
    async fn every_put_adds_a_version_and_head_sees_the_latest() {
        let store = MemoryStore::new("");
        let key = ObjectKey::tmp("", uuid::Uuid::nil());
        for data in [&b"one"[..], &b"three"[..]] {
            store
                .put_stream(&key, body_from_bytes(Bytes::copy_from_slice(data)), 100)
                .await
                .expect("puts");
        }
        assert_eq!(store.head(&key).await.expect("heads"), Some(5));
        let versions = store.objects.read().expect("lock")[key.as_str()].len();
        assert_eq!(versions, 2);
    }
}
