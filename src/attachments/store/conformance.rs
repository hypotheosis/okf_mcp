//! The test suite every [`AttachmentStore`] backend must pass, as a macro.
//!
//! A backend's test module calls [`crate::attachment_store_conformance!`] with an expression that
//! builds a [`Fixture`] (a store plus whatever keeps it alive, such as a temporary
//! directory):
//!
//! ```ignore
//! attachment_store_conformance!(async {
//!     Fixture::new(MemoryStore::new("bucket-prefix"), "bucket-prefix")
//! });
//! ```
//!
//! The expression may also yield `Option<Fixture>`: `None` skips the test (see [`MaybeFixture`]).
//! Task 5 instantiates it for the S3 backend. Each test gets a fresh fixture. Behaviour
//! only one backend has (the filesystem's interrupted copy and device check, the memory
//! fake's outage switch) is tested in that backend's own module.
//!
//! In Rust a `macro_rules!` macro pastes code at each call site, which is how one suite
//! becomes a separate set of `#[tokio::test]` functions per backend.

use std::any::Any;
use std::sync::Arc;

use bytes::Bytes;
use futures_util::StreamExt;
use sha2::{Digest as _, Sha256};
use uuid::Uuid;

use super::{AttachmentError, AttachmentStore, BodyStream, ObjectKey};
use crate::attachments::manifest::Digest;

/// A store under test, the key prefix it was built with, and anything that must outlive it.
pub struct Fixture {
    /// The backend.
    pub store: Arc<dyn AttachmentStore>,
    /// The key prefix the store was built with (may be empty).
    pub prefix: String,
    /// Held so a temporary directory is deleted only after the test ends.
    _keep_alive: Option<Box<dyn Any + Send + Sync>>,
}

impl Fixture {
    /// Wraps `store`.
    ///
    /// # Arguments
    /// * `store` - the backend, built with `prefix`.
    /// * `prefix` - the key prefix the backend was built with.
    ///
    /// # Returns
    /// The fixture.
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(uninstrumented_fn, reason = "test support")
    )]
    pub fn new(store: impl AttachmentStore + 'static, prefix: &str) -> Self {
        Self {
            store: Arc::new(store),
            prefix: prefix.to_string(),
            _keep_alive: None,
        }
    }

    /// Keeps `guard` (a `tempfile::TempDir`, a container handle) alive as long as the
    /// fixture.
    ///
    /// # Arguments
    /// * `guard` - the value to hold.
    ///
    /// # Returns
    /// The fixture.
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(uninstrumented_fn, reason = "test support")
    )]
    pub fn keeping<T: Any + Send + Sync>(mut self, guard: T) -> Self {
        self._keep_alive = Some(Box::new(guard));
        self
    }

    /// A fresh temporary key.
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(uninstrumented_fn, reason = "test support")
    )]
    pub fn tmp_key(&self) -> ObjectKey {
        ObjectKey::tmp(&self.prefix, Uuid::new_v4())
    }

    /// The content key of `digest` in catalog 1.
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(uninstrumented_fn, reason = "test support")
    )]
    pub fn blob_key(&self, digest: &Digest) -> ObjectKey {
        ObjectKey::blob(&self.prefix, 1, digest)
    }
}

/// What a conformance expression may yield: a [`Fixture`], or an `Option` of one, where
/// `None` means "skip this test" (an S3 backend whose test server is not running prints
/// why and yields `None`, so a machine without one runs the rest of the suite).
pub trait MaybeFixture {
    /// The fixture, if the test should run.
    fn into_option(self) -> Option<Fixture>;
}

impl MaybeFixture for Fixture {
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(uninstrumented_fn, reason = "test support")
    )]
    fn into_option(self) -> Option<Fixture> {
        Some(self)
    }
}

impl MaybeFixture for Option<Fixture> {
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(uninstrumented_fn, reason = "test support")
    )]
    fn into_option(self) -> Option<Fixture> {
        self
    }
}

/// The SHA-256 of `data`, computed independently of the stores.
#[cfg_attr(
    dylint_lib = "hyp_tracing",
    allow(uninstrumented_fn, reason = "test support")
)]
pub fn sha256(data: &[u8]) -> Digest {
    Digest::from_bytes(Sha256::digest(data).into())
}

/// `data` as a stream of chunks of at most `chunk` bytes.
#[cfg_attr(
    dylint_lib = "hyp_tracing",
    allow(uninstrumented_fn, reason = "test support")
)]
pub fn chunked(data: &[u8], chunk: usize) -> BodyStream {
    super::body_from_chunks(data.chunks(chunk).map(Bytes::copy_from_slice).collect())
}

/// A stream that yields `first`, then fails, as a dropped connection does.
#[cfg_attr(
    dylint_lib = "hyp_tracing",
    allow(uninstrumented_fn, reason = "test support")
)]
pub fn failing_after(first: &[u8]) -> BodyStream {
    let items = vec![
        Ok(Bytes::copy_from_slice(first)),
        Err(std::io::Error::other("connection reset")),
    ];
    Box::pin(futures_util::stream::iter(items))
}

/// Reads the whole object at `key`. Only for small test objects.
///
/// # Errors
/// Whatever `get_stream` or the stream returns.
#[cfg_attr(
    dylint_lib = "hyp_tracing",
    allow(uninstrumented_fn, reason = "test support")
)]
pub async fn read_all(
    store: &dyn AttachmentStore,
    key: &ObjectKey,
) -> Result<Vec<u8>, AttachmentError> {
    let mut body = store.get_stream(key).await?;
    let mut out = Vec::new();
    while let Some(chunk) = body.next().await {
        out.extend_from_slice(&chunk.map_err(|error| AttachmentError::from_io(&error))?);
    }
    Ok(out)
}

/// Instantiates the conformance suite for one backend. See the module docs.
///
/// The argument is an expression (usually an `async` block) that evaluates to a
/// [`Fixture`](crate::attachments::store::conformance::Fixture). The tests are generated
/// inside a `conformance` module of the caller's.
#[macro_export]
macro_rules! attachment_store_conformance {
    ($make:expr) => {
        mod conformance {
            use super::*;
            use $crate::attachments::store::conformance::{
                chunked, failing_after, read_all, sha256,
            };
            use $crate::attachments::store::AttachmentError;

            /// A body long enough to span several chunks.
            fn sample() -> Vec<u8> {
                (0..70_000u32).map(|n| (n % 251) as u8).collect()
            }

            /// `None` when the backend's test server is not available; the expression
            /// has already printed why (see `MaybeFixture`).
            async fn fixture() -> Option<$crate::attachments::store::conformance::Fixture> {
                $crate::attachments::store::conformance::MaybeFixture::into_option($make.await)
            }

            #[tokio::test]
            async fn put_then_get_round_trips() {
                let Some(fixture) = fixture().await else {
                    return;
                };
                let data = sample();
                let key = fixture.tmp_key();
                let (digest, size) = fixture
                    .store
                    .put_stream(&key, chunked(&data, 8_192), u64::MAX)
                    .await
                    .expect("puts");
                assert_eq!(digest, sha256(&data));
                assert_eq!(size, data.len() as u64);
                assert_eq!(
                    fixture.store.head(&key).await.expect("heads"),
                    Some(data.len() as u64)
                );
                assert_eq!(read_all(&*fixture.store, &key).await.expect("reads"), data);
            }

            #[tokio::test]
            async fn put_over_max_leaves_nothing() {
                let Some(fixture) = fixture().await else {
                    return;
                };
                let data = sample();
                let over = fixture.tmp_key();
                let error = fixture
                    .store
                    .put_stream(&over, chunked(&data, 4_096), data.len() as u64 - 1)
                    .await
                    .expect_err("one byte over the cap");
                assert!(matches!(error, AttachmentError::TooLarge { max } if max == data.len() as u64 - 1));
                assert_eq!(fixture.store.head(&over).await.expect("heads"), None);
                // A body of exactly `max` bytes is accepted.
                let exact = fixture.tmp_key();
                fixture
                    .store
                    .put_stream(&exact, chunked(&data, 4_096), data.len() as u64)
                    .await
                    .expect("exactly at the cap");
            }

            #[tokio::test]
            async fn a_failing_body_leaves_nothing() {
                let Some(fixture) = fixture().await else {
                    return;
                };
                let key = fixture.tmp_key();
                let error = fixture
                    .store
                    .put_stream(&key, failing_after(b"partial"), 100)
                    .await
                    .expect_err("the stream fails");
                assert!(matches!(error, AttachmentError::Unavailable(_)), "{error:?}");
                assert_eq!(fixture.store.head(&key).await.expect("heads"), None);
            }

            #[tokio::test]
            async fn promote_is_idempotent() {
                let Some(fixture) = fixture().await else {
                    return;
                };
                let data = sample();
                let from = fixture.tmp_key();
                let (digest, _) = fixture
                    .store
                    .put_stream(&from, chunked(&data, 8_192), u64::MAX)
                    .await
                    .expect("puts");
                let to = fixture.blob_key(&digest);
                fixture.store.promote(&from, &to).await.expect("promotes");
                fixture.store.promote(&from, &to).await.expect("promotes again");
                assert_eq!(read_all(&*fixture.store, &to).await.expect("reads"), data);
            }

            #[tokio::test]
            async fn promote_keeps_an_existing_target() {
                let Some(fixture) = fixture().await else {
                    return;
                };
                let from = fixture.tmp_key();
                let to = fixture.tmp_key();
                fixture
                    .store
                    .put_stream(&to, chunked(b"original", 4), 100)
                    .await
                    .expect("puts the target");
                fixture
                    .store
                    .put_stream(&from, chunked(b"newcomer", 4), 100)
                    .await
                    .expect("puts the source");
                fixture.store.promote(&from, &to).await.expect("promotes");
                assert_eq!(
                    read_all(&*fixture.store, &to).await.expect("reads"),
                    b"original"
                );
            }

            #[tokio::test]
            async fn promote_leaves_the_source() {
                let Some(fixture) = fixture().await else {
                    return;
                };
                let from = fixture.tmp_key();
                let to = fixture.tmp_key();
                fixture
                    .store
                    .put_stream(&from, chunked(b"bytes", 2), 100)
                    .await
                    .expect("puts");
                fixture.store.promote(&from, &to).await.expect("promotes");
                assert_eq!(fixture.store.head(&from).await.expect("heads"), Some(5));
                assert_eq!(fixture.store.head(&to).await.expect("heads"), Some(5));
            }

            #[tokio::test]
            async fn promote_of_a_missing_source_is_not_found() {
                let Some(fixture) = fixture().await else {
                    return;
                };
                let error = fixture
                    .store
                    .promote(&fixture.tmp_key(), &fixture.tmp_key())
                    .await
                    .expect_err("nothing to promote");
                assert!(matches!(error, AttachmentError::NotFound), "{error:?}");
            }

            #[tokio::test]
            async fn delete_all_versions_removes_every_version() {
                let Some(fixture) = fixture().await else {
                    return;
                };
                let key = fixture.tmp_key();
                // Two puts to one key make two versions on a versioned backend.
                for data in [&b"first"[..], &b"second"[..]] {
                    fixture
                        .store
                        .put_stream(&key, chunked(data, 3), 100)
                        .await
                        .expect("puts");
                }
                fixture.store.delete_all_versions(&key).await.expect("deletes");
                assert_eq!(fixture.store.head(&key).await.expect("heads"), None);
                assert!(matches!(
                    fixture.store.get_stream(&key).await,
                    Err(AttachmentError::NotFound)
                ));
                // Deleting what is not there succeeds.
                fixture.store.delete_all_versions(&key).await.expect("deletes nothing");
            }

            #[tokio::test]
            async fn head_of_missing_is_none() {
                let Some(fixture) = fixture().await else {
                    return;
                };
                assert_eq!(
                    fixture.store.head(&fixture.tmp_key()).await.expect("heads"),
                    None
                );
            }

            #[tokio::test]
            async fn get_of_missing_is_not_found() {
                let Some(fixture) = fixture().await else {
                    return;
                };
                assert!(matches!(
                    fixture.store.get_stream(&fixture.tmp_key()).await,
                    Err(AttachmentError::NotFound)
                ));
            }

            #[tokio::test]
            async fn sweep_tmp_reclaims_only_old_tmp_objects() {
                let Some(fixture) = fixture().await else {
                    return;
                };
                let tmp = fixture.tmp_key();
                let (digest, _) = fixture
                    .store
                    .put_stream(&tmp, chunked(b"upload", 3), 100)
                    .await
                    .expect("puts the tmp object");
                fixture
                    .store
                    .put_stream(&fixture.tmp_key(), chunked(b"content", 3), 100)
                    .await
                    .expect("puts a second tmp object");
                let blob = fixture.blob_key(&digest);
                fixture
                    .store
                    .promote(&tmp, &blob)
                    .await
                    .expect("promotes to a content key");
                // Nothing is older than an hour ago.
                let none = fixture
                    .store
                    .sweep_tmp(chrono::Utc::now() - chrono::Duration::hours(1))
                    .await
                    .expect("sweeps");
                assert_eq!(none.versions_deleted, 0);
                assert!(fixture.store.head(&tmp).await.expect("heads").is_some());
                // Everything is older than an hour from now; content keys are not tmp.
                let swept = fixture
                    .store
                    .sweep_tmp(chrono::Utc::now() + chrono::Duration::hours(1))
                    .await
                    .expect("sweeps");
                assert_eq!(swept.versions_deleted, 2);
                assert_eq!(fixture.store.head(&tmp).await.expect("heads"), None);
                assert!(fixture.store.head(&blob).await.expect("heads").is_some());
            }
        }
    };
}
