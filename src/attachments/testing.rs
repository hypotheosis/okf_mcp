//! Test fixtures for the ingest, tool and upload-route tests (plan Task 8):
//! an app with attachments enabled over a filesystem bucket, one catalog `pg`,
//! and a user's write key with an open changeset.

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, Utc};

use sqlx::PgPool;

use crate::attachments::buckets::{
    default_credential, BucketBackend, BucketName, BucketRow, DownloadMode,
};
use crate::clock::{Clock, SystemClock};
use crate::config::{AttachmentsConfig, Config};
use crate::mcp::context::ToolContext;
use crate::mcp::testing::{app_at, cached_principal, context, open, stored_secret_of, TestApp};
use crate::store::keys::Access;

/// A concept every test attaches to.
pub(crate) const NOTE: &str = "---\ntype: Note\ntitle: A\ndescription: A note.\n---\n# A\n";

/// An attachments-enabled app with one catalog and one open changeset.
pub(crate) struct Fixture {
    /// The loaded app.
    pub(crate) test: TestApp,
    /// The user's write key.
    pub(crate) ctx: ToolContext,
    /// The open changeset's handle.
    pub(crate) handle: String,
    /// The bucket's directory and the signing key's: dropped with the fixture.
    pub(crate) dir: tempfile::TempDir,
}

/// The filesystem `default` bucket under `root`.
///
/// # Arguments
/// * `root` - the directory to keep objects in.
///
/// # Returns
/// The row.
#[cfg_attr(
    dylint_lib = "hyp_tracing",
    allow(uninstrumented_fn, reason = "a test helper")
)]
pub(crate) fn filesystem_bucket(root: &Path) -> BucketRow {
    BucketRow {
        name: BucketName::default_bucket(),
        backend: BucketBackend::Filesystem,
        bucket: None,
        region: None,
        endpoint: None,
        public_endpoint: None,
        force_path_style: false,
        root: Some(root.to_path_buf()),
        download: DownloadMode::Proxy,
        prefix: String::new(),
        credential: default_credential(),
    }
}

/// The configuration of an attachments-enabled server: a filesystem bucket
/// under `dir`, a signing key file there, and a `public_url`.
///
/// # Arguments
/// * `dir` - a directory the test owns.
///
/// # Returns
/// The configuration; tests change what they need.
#[cfg_attr(
    dylint_lib = "hyp_tracing",
    allow(uninstrumented_fn, reason = "a test helper")
)]
pub(crate) fn enabled_config(dir: &Path) -> Config {
    let key_file = dir.join("token.key");
    std::fs::write(&key_file, [7u8; 32]).expect("write the signing key");
    std::fs::create_dir_all(dir.join("bucket")).expect("create the bucket directory");
    Config {
        public_url: Some("https://example.com".to_string()),
        attachments: AttachmentsConfig {
            enabled: true,
            token_signing_key_file: Some(key_file),
            default_bucket: Some(filesystem_bucket(&dir.join("bucket"))),
            ..AttachmentsConfig::default()
        },
        ..Config::default()
    }
}

/// An app with attachments enabled, catalog `pg` holding `a.md` and `extra`,
/// and the user's write key.
///
/// # Arguments
/// * `dir` - the test's directory.
/// * `config` - the configuration (usually [`enabled_config`], adjusted).
/// * `extra` - more files for `pg`.
///
/// # Returns
/// The app and the user's context (no changeset yet).
///
/// # Panics
/// If setup fails: a broken test.
pub(crate) async fn app_and_user(config: Config, extra: &[(&str, &str)]) -> (TestApp, ToolContext) {
    app_and_user_with_clock(config, extra, Arc::new(SystemClock)).await
}

/// A clock a test moves by hand.
pub(crate) struct MovableClock(Mutex<DateTime<Utc>>);

impl MovableClock {
    /// A clock at `start`.
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(uninstrumented_fn, reason = "test double")
    )]
    pub(crate) fn new(start: DateTime<Utc>) -> Self {
        Self(Mutex::new(start))
    }

    /// Moves the clock forward by `by`.
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(uninstrumented_fn, reason = "test double")
    )]
    pub(crate) fn advance(&self, by: Duration) {
        *self.0.lock().expect("clock lock") += chrono::Duration::from_std(by).expect("a duration");
    }
}

impl Clock for MovableClock {
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(uninstrumented_fn, reason = "test double")
    )]
    fn now(&self) -> DateTime<Utc> {
        *self.0.lock().expect("clock lock")
    }
}

/// [`app_and_user`] with the server's clock set to `clock`.
///
/// # Panics
/// If setup fails: a broken test.
pub(crate) async fn app_and_user_with_clock(
    config: Config,
    extra: &[(&str, &str)],
    clock: Arc<dyn Clock>,
) -> (TestApp, ToolContext) {
    let mut files = vec![("a.md", NOTE), ("AGENTS.md", "# Agents\n")];
    files.extend_from_slice(extra);
    let default_bucket = config.attachments.default_bucket.clone();
    let test = app_at(&[("pg", &files)], config, Utc::now(), clock).await;
    // The test app loads without `App::load`'s start-up step, which seeds the
    // `default` bucket's row from the configuration.
    if let Some(default) = default_bucket {
        crate::store::buckets::seed_default(
            test.app.accounts().executor(),
            &default,
            chrono::Utc::now(),
        )
        .await
        .expect("seed the default bucket");
    }
    let secret = stored_secret_of(
        &test,
        crate::db::TEST_USER,
        "laptop",
        Access::Write,
        &["pg"],
        false,
    )
    .await;
    let ctx = context(&test, cached_principal(&test, &secret).await, None);
    (test, ctx)
}

/// [`app_and_user`] with attachments on, adjusted by `tweak`, and an open changeset.
///
/// # Arguments
/// * `tweak` - changes the configuration before the app loads.
///
/// # Returns
/// The fixture.
///
/// # Panics
/// If setup fails: a broken test.
pub(crate) async fn fixture(tweak: impl FnOnce(&mut Config)) -> Fixture {
    fixture_with(&[], tweak).await
}

/// [`fixture`] with more files in `pg`.
///
/// # Arguments
/// * `extra` - paths and contents to add.
/// * `tweak` - changes the configuration before the app loads.
///
/// # Returns
/// The fixture.
///
/// # Panics
/// If setup fails: a broken test.
pub(crate) async fn fixture_with(
    extra: &[(&str, &str)],
    tweak: impl FnOnce(&mut Config),
) -> Fixture {
    fixture_with_clock(extra, tweak, Arc::new(SystemClock)).await
}

/// [`fixture_with`] with the server's clock set to `clock`.
///
/// # Panics
/// If setup fails: a broken test.
pub(crate) async fn fixture_with_clock(
    extra: &[(&str, &str)],
    tweak: impl FnOnce(&mut Config),
    clock: Arc<dyn Clock>,
) -> Fixture {
    let dir = tempfile::tempdir().expect("a temporary directory");
    let mut config = enabled_config(dir.path());
    tweak(&mut config);
    let (test, ctx) = app_and_user_with_clock(config, extra, clock).await;
    let handle = open(&ctx).await;
    Fixture {
        test,
        ctx,
        handle,
        dir,
    }
}

impl Fixture {
    /// The catalog's store pool.
    pub(crate) fn pool(&self) -> PgPool {
        crate::db::store_pool(self.test.app.accounts().executor())
    }

    /// Ends every purge hold ([`crate::attachments::purge_hold`]) by moving
    /// its purge back past the hold, so the purged bytes may be attached again.
    pub(crate) async fn expire_purge_holds(&self) {
        sqlx::query(
            "UPDATE attachment_purged_digests SET purged_at = purged_at - interval '1 day'",
        )
        .execute(&self.pool())
        .await
        .expect("expire the purge holds");
    }

    /// The registry id of `pg`.
    pub(crate) async fn catalog_id(&self) -> i64 {
        self.test
            .app
            .catalog("pg")
            .await
            .expect("load the catalog")
            .expect("the catalog exists")
            .id()
    }

    /// How many rows `table` holds (`attachment_blobs`, `attachment_text`, `attachment_uploads`,
    /// `attachment_purged_digests`).
    pub(crate) async fn count(&self, table: &'static str) -> i64 {
        let sql = match table {
            "attachment_blobs" => "SELECT count(*) FROM attachment_blobs",
            "attachment_text" => "SELECT count(*) FROM attachment_text",
            "attachment_uploads" => "SELECT count(*) FROM attachment_uploads",
            "attachment_purged_digests" => "SELECT count(*) FROM attachment_purged_digests",
            other => panic!("not a table the tests count: {other}"),
        };
        sqlx::query_scalar(sql)
            .fetch_one(&self.pool())
            .await
            .expect("count rows")
    }

    /// How many regular files the bucket directory holds.
    pub(crate) fn objects(&self) -> usize {
        fn walk(dir: &Path) -> usize {
            let Ok(entries) = std::fs::read_dir(dir) else {
                return 0;
            };
            entries
                .flatten()
                .map(|entry| {
                    let path = entry.path();
                    if path.is_dir() {
                        walk(&path)
                    } else {
                        1
                    }
                })
                .sum()
        }
        walk(&self.dir.path().join("bucket"))
    }

    /// The changeset's entries as `(path, content)`.
    pub(crate) async fn entries(&self) -> Vec<(String, Option<Vec<u8>>)> {
        sqlx::query_as(
            "SELECT e.path, e.content FROM changeset_entries e \
             JOIN changesets c ON c.id = e.changeset_id WHERE c.handle = $1 ORDER BY e.path",
        )
        .bind(&self.handle)
        .fetch_all(&self.pool())
        .await
        .expect("read the entries")
    }
}

impl Fixture {
    /// Turns the `default` bucket into an S3 row that presigns, backed by an
    /// in-memory store, so `get_attachment` mints presigned URLs without a
    /// network.
    ///
    /// # Returns
    /// The store behind the bucket, to write objects into or fail.
    ///
    /// # Panics
    /// If the registry cannot be updated: a broken test.
    pub(crate) async fn presigned_memory_bucket(
        &self,
    ) -> std::sync::Arc<crate::attachments::store::memory::MemoryStore> {
        let accounts = self.test.app.accounts().executor();
        sqlx::query(
            "UPDATE buckets SET backend = 's3', bucket = 'attachments', root = NULL, \
             download = 'presign' WHERE name = 'default'",
        )
        .execute(accounts)
        .await
        .expect("make the default bucket presign");
        let name = BucketName::default_bucket();
        let buckets = self.test.app.buckets();
        buckets.forget(&name).await;
        let store = std::sync::Arc::new(crate::attachments::store::memory::MemoryStore::new(""));
        buckets.install_for_test(&name, store.clone()).await;
        store
    }

    /// Removes the `default` bucket's row, so the bucket cannot be opened: an
    /// unreachable bucket, as far as a download can tell.
    ///
    /// # Panics
    /// If the registry cannot be updated: a broken test.
    pub(crate) async fn lose_the_bucket(&self) {
        sqlx::query("DELETE FROM buckets WHERE name = 'default'")
            .execute(self.test.app.accounts().executor())
            .await
            .expect("delete the default bucket's row");
        self.test
            .app
            .buckets()
            .forget(&BucketName::default_bucket())
            .await;
    }
}

/// Text of `words` distinct eight-letter words, space separated, in a
/// scrambled order: its `tsvector` is about twice its size, so a few hundred
/// kilobytes of it pass PostgreSQL's 1 MiB `tsvector` cap.
///
/// The index is multiplied by a constant coprime to 26 modulo 26^8, so the
/// words are distinct and read as noise.
pub(crate) fn high_vocabulary_text(words: u64) -> String {
    const SPACE: u64 = 26u64.pow(8);
    let mut text = String::with_capacity(usize::try_from(words * 9).unwrap_or(0));
    for index in 0..words {
        let mut value = index * 7919 % SPACE;
        let mut word = [b'a'; 8];
        for slot in word.iter_mut().rev() {
            *slot = b'a' + u8::try_from(value % 26).unwrap_or(0);
            value /= 26;
        }
        text.push_str(std::str::from_utf8(&word).unwrap_or_default());
        text.push(' ');
    }
    text
}
