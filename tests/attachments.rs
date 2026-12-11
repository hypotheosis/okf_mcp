//! Attachments end to end (milestone 23, Task 18): one server, a MinIO with
//! two versioned buckets (`default` and `acme`), two catalog stores, and a
//! catalog for each of two teams. Team A's store is pinned to the bucket
//! `acme`; team B's uses `default`.
//!
//! For each team the test attaches a file with a real `PUT` and a small one
//! inline, publishes, searches the attachment text, downloads both files
//! (presign mode, then proxy mode, which the test switches to through the API
//! and a restart), moves the concept, reverts the move, exports the catalog,
//! imports it into a new catalog and purges a file as the owner. It then
//! checks which bucket holds each catalog's objects, purges a digest held by
//! all four catalogs as an operator, and takes team A's bucket away.
//!
//! The S3 server is the one `scripts/test-s3.sh` starts (`TEST_S3_ENDPOINT`
//! and the two key variables); without it the test says so and returns, as the
//! S3 backend's own tests do. The test never stops, restarts or reconfigures
//! that server. To take team A's bucket away it puts a forwarding proxy
//! ([`StoreProxy`]) between the server and the bucket's endpoint and stops the
//! proxy: connections are cut and the port is closed, so a new connect is
//! refused, as when a storage host goes down.
//!
//! Known limit, deliberately not asserted past: in presign mode a purge cannot
//! revoke a URL that was already issued (`docs/operations.md`, "Known
//! limits"). The test asserts the proxy-mode 410 and that no object version
//! remains in either bucket, and that the purged bytes cannot be attached
//! again while an older presigned URL could still be valid (#1504).

use crate::support;

use std::collections::BTreeSet;
use std::path::Path;
use std::time::{Duration, Instant};

use aws_sdk_s3::config::{BehaviorVersion, Credentials, Region};
use aws_sdk_s3::types::{BucketVersioningStatus, VersioningConfiguration};
use bytes::Bytes;
use chrono::Utc;
use okf_mcp::attachments::buckets::{BucketBackend, BucketName, BucketRow, DownloadMode};
use okf_mcp::config::{AttachmentsConfig, Config};
use okf_mcp::labels::DisplayName;
use okf_mcp::store::audit::AuditActor;
use okf_mcp::store::catalogs::{self, NewCatalog};
use okf_mcp::store::import::{import, ImportOptions, ImportScope};
use okf_mcp::store::keys::{self, Access, Grants, NewKey};
use okf_mcp::store::stores::{self as store_rows, CredentialKind, StoreLocation, StoreRow};
use okf_mcp::store::teams;
use okf_mcp::store::users::{self, AdminChange, NewUser};
use okf_mcp::stores::StoreName;
use serde_json::{json, Value};
use sha2::{Digest as _, Sha256};
use support::pg::STORE_PASSWORD_VAR;
use support::server::{applied, call, files, open_changeset, structured, Client, TestServer};
use support::stores::StoreProxy;
use url::Url;
use uuid::Uuid;

/// The longest any step may take: a hung call fails the test, naming it.
const STEP: Duration = Duration::from_secs(120);

/// The server's `public_url`. Links name it; the test sends the requests to
/// the server's real address instead.
const PUBLIC_URL: &str = "https://example.com";

/// The credential reference both buckets use: `TEST_S3_ACCESS_KEY_ID` and
/// `TEST_S3_SECRET_ACCESS_KEY`.
const CREDENTIAL: &str = "env:TEST_S3";

/// The concept every attachment belongs to.
const NOTE: &str = "---\ntype: Note\ntitle: Note\n---\n# Note\nThe body.\n";

/// The size of the file uploaded with a `PUT`: a few chunks.
const SHARED_SIZE: usize = 300 * 1024;

/// The mail an operator's purge sends each owner.
const PURGE_MAIL: &str = "An operator removed attachments%";

/// Bounds `step` by [`STEP`].
///
/// # Panics
/// With `what`, if the step does not finish in time.
async fn within<T>(what: &str, step: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(STEP, step)
        .await
        .unwrap_or_else(|_| panic!("timed out: {what}"))
}

/// Where the S3 server is and how to sign in to it.
#[derive(Clone)]
struct Minio {
    endpoint: String,
    key_id: String,
    secret: String,
}

impl Minio {
    /// The server named by the variables `scripts/test-s3.sh` exports, or
    /// `None` (after saying why) when they are not all set.
    fn from_env() -> Option<Self> {
        let get = |name: &str| std::env::var(name).ok().filter(|value| !value.is_empty());
        match (
            get("TEST_S3_ENDPOINT"),
            get("TEST_S3_ACCESS_KEY_ID"),
            get("TEST_S3_SECRET_ACCESS_KEY"),
        ) {
            (Some(endpoint), Some(key_id), Some(secret)) => Some(Self {
                endpoint,
                key_id,
                secret,
            }),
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

    /// A client for the S3 server at `endpoint` (the server itself, or a
    /// proxy in front of it).
    fn client(&self, endpoint: &str) -> aws_sdk_s3::Client {
        let credentials = Credentials::new(&self.key_id, &self.secret, None, None, "attachments");
        let config = aws_sdk_s3::Config::builder()
            .behavior_version(BehaviorVersion::latest())
            .region(Region::new("us-east-1"))
            .endpoint_url(endpoint)
            .credentials_provider(credentials)
            .force_path_style(true)
            .build();
        aws_sdk_s3::Client::from_conf(config)
    }

    /// Creates a bucket with versioning on, so "no version remains" is a
    /// statement about every version and delete marker.
    ///
    /// # Panics
    /// If the server refuses.
    async fn create_versioned(&self, bucket: &str) {
        let client = self.client(&self.endpoint);
        client
            .create_bucket()
            .bucket(bucket)
            .send()
            .await
            .expect("create the bucket");
        client
            .put_bucket_versioning()
            .bucket(bucket)
            .versioning_configuration(
                VersioningConfiguration::builder()
                    .status(BucketVersioningStatus::Enabled)
                    .build(),
            )
            .send()
            .await
            .expect("turn versioning on");
    }

    /// The keys of the current objects in `bucket`, tmp objects left out.
    ///
    /// # Panics
    /// If the server refuses.
    async fn keys(&self, bucket: &str) -> Vec<String> {
        let client = self.client(&self.endpoint);
        let mut pages = client
            .list_objects_v2()
            .bucket(bucket)
            .into_paginator()
            .send();
        let mut keys = Vec::new();
        while let Some(page) = pages.next().await {
            let page = page.expect("list the objects");
            keys.extend(
                page.contents()
                    .iter()
                    .filter_map(|object| object.key())
                    .filter(|key| !key.starts_with("tmp/"))
                    .map(str::to_string),
            );
        }
        keys.sort_unstable();
        keys
    }

    /// The keys of every object version and delete marker in `bucket`.
    ///
    /// # Panics
    /// If the server refuses.
    async fn versions(&self, bucket: &str) -> Vec<(String, String)> {
        let client = self.client(&self.endpoint);
        let mut found = Vec::new();
        let (mut key_marker, mut version_marker) = (None, None);
        loop {
            let page = client
                .list_object_versions()
                .bucket(bucket)
                .set_key_marker(key_marker.take())
                .set_version_id_marker(version_marker.take())
                .send()
                .await
                .expect("list the versions");
            let versions = page.versions().iter().map(|v| (v.key(), v.version_id()));
            let markers = page
                .delete_markers()
                .iter()
                .map(|m| (m.key(), m.version_id()));
            found.extend(versions.chain(markers).map(|(key, version)| {
                (
                    key.unwrap_or_default().to_string(),
                    version.unwrap_or_default().to_string(),
                )
            }));
            if page.is_truncated() != Some(true) {
                return found;
            }
            key_marker = page.next_key_marker().map(str::to_string);
            version_marker = page.next_version_id_marker().map(str::to_string);
        }
    }

    /// Deletes every version in `bucket`, then the bucket. Best effort: a
    /// server that outlives the run should not keep this test's buckets.
    async fn remove(&self, bucket: &str) {
        let client = self.client(&self.endpoint);
        for (key, version) in self.versions(bucket).await {
            let _ = client
                .delete_object()
                .bucket(bucket)
                .key(key)
                .version_id(version)
                .send()
                .await;
        }
        let _ = client.delete_bucket().bucket(bucket).send().await;
    }
}

/// One team: its user, key, catalogs and the files it attached.
struct Team {
    /// The user, and the personal team that owns the catalogs.
    user: &'static str,
    /// The user's address, which the operator's purge mails.
    email: String,
    /// A write key of the user.
    key: String,
    /// The catalog the flow runs in.
    catalog: &'static str,
    /// The catalog the export is imported into.
    copy: &'static str,
    /// The bucket (in the S3 server) holding the team's objects.
    bucket: String,
    /// Registry ids of the two catalogs.
    ids: Vec<i64>,
    /// The digest of the file uploaded with a `PUT`.
    shared_digest: String,
    /// The digest of the inline file.
    notes_digest: String,
}

/// The whole setup.
struct World {
    server: TestServer,
    minio: Minio,
    /// The proxy between the server and team A's bucket.
    proxy: StoreProxy,
    /// The directory holding the signing key.
    dir: tempfile::TempDir,
    /// The S3 bucket behind `default`.
    default_bucket: String,
    /// The S3 bucket behind `acme`.
    acme_bucket: String,
    /// An admin user's every-catalog key.
    staff_key: String,
    /// The proxy's address, as the bucket `acme`'s endpoint.
    acme_endpoint: String,
    teams: Vec<Team>,
}

/// The bytes uploaded with a `PUT`: pseudo-random, not text.
fn shared_bytes() -> Vec<u8> {
    // A xorshift sequence: it does not compress, so the archive's size shows
    // whether it holds the bytes.
    let mut state = 0x2545_f491_4f6c_dd1d_u64;
    (0..SHARED_SIZE)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 32) as u8
        })
        .collect()
}

/// The hex SHA-256 of `bytes`.
fn hex_digest(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// The server's settings: attachments on over the S3 bucket `default_bucket`,
/// whose downloads follow `download`.
fn config(dir: &Path, minio: &Minio, default_bucket: &str, download: DownloadMode) -> Config {
    let key_file = dir.join("token.key");
    if !key_file.exists() {
        std::fs::write(&key_file, [11u8; 32]).expect("write the signing key");
    }
    Config {
        public_url: Some(PUBLIC_URL.to_string()),
        store_connect_timeout: Duration::from_secs(2),
        attachments: AttachmentsConfig {
            enabled: true,
            token_signing_key_file: Some(key_file),
            default_bucket: Some(BucketRow {
                name: BucketName::default_bucket(),
                backend: BucketBackend::S3,
                bucket: Some(default_bucket.to_string()),
                region: Some("us-east-1".to_string()),
                endpoint: Some(Url::parse(&minio.endpoint).expect("the endpoint")),
                public_endpoint: None,
                force_path_style: true,
                root: None,
                download,
                prefix: String::new(),
                credential: CREDENTIAL.to_string(),
            }),
            ..AttachmentsConfig::default()
        },
        ..Config::default()
    }
}

/// A registry id of catalog `name`.
async fn catalog_id(server: &TestServer, name: &str) -> i64 {
    sqlx::query_scalar("SELECT id FROM catalogs WHERE name = $1")
        .bind(name)
        .fetch_one(&server.db.pool)
        .await
        .expect("the catalog's id")
}

/// Creates catalog `name` for team `owner_team`; with `note`, holding
/// `note.md`. Returns its registry id.
async fn create_catalog(server: &TestServer, name: &str, owner_team: &str, note: bool) -> i64 {
    let actor = AuditActor::cli();
    let new = NewCatalog {
        name,
        display_name: &DisplayName::default(),
        description: "",
        owner_team,
    };
    let created = applied(&server.app, async {
        catalogs::create_in(server.app.stores(), &new, &actor, Utc::now()).await
    })
    .await
    .expect("create the catalog");
    if note {
        let store: String = sqlx::query_scalar("SELECT store FROM catalogs WHERE id = $1")
            .bind(created.id)
            .fetch_one(&server.db.pool)
            .await
            .expect("the catalog's store");
        let db = server
            .app
            .stores()
            .get(&StoreName::parse(&store).expect("a store name"))
            .await
            .expect("open the store");
        let options = ImportOptions {
            replace: false,
            scope: ImportScope::Everything,
            expect_generation: None,
            expect_catalog_id: None,
            actor: "tester",
            audit: &actor,
            now: Utc::now(),
        };
        import(
            &db,
            name,
            files(&[("index.md", "# Index\n"), ("note.md", NOTE)]),
            &options,
        )
        .await
        .expect("import the note");
    }
    catalog_id(server, name).await
}

/// Creates a user with an address and a write key reaching every catalog it
/// may read.
async fn create_user(server: &TestServer, name: &str, email: &str) {
    let pool = &server.db.pool;
    let actor = AuditActor::cli();
    applied(&server.app, async {
        users::create(
            pool,
            &NewUser {
                name,
                display_name: &DisplayName::default(),
            },
            &actor,
            Utc::now(),
        )
        .await
        .expect("create the user");
        users::set_email(pool, name, Some(email), &actor, Utc::now())
            .await
            .expect("set the address");
    })
    .await;
}

/// A key `<user>-<access>` of `user` reaching every catalog it may read.
async fn key_of(server: &TestServer, user: &str, access: Access, catalogs: &[String]) -> String {
    let name = format!("{user}-key");
    let new = NewKey {
        name: &name,
        access,
        maintenance_report: false,
        grants: if catalogs.is_empty() {
            Grants::All
        } else {
            Grants::Catalogs(catalogs)
        },
        default_catalog: None,
        actor: &name,
        user,
        self_issued: false,
        expires_at: None,
        levels: &[],
    };
    keys::create(&server.db.pool, &new, &AuditActor::cli(), Utc::now())
        .await
        .expect("create the key")
}

/// Sends a request to the server's API as `key`; returns the status and the
/// JSON body.
async fn api(
    world_base: &str,
    key: &str,
    method: reqwest::Method,
    path: &str,
    body: Option<Value>,
) -> (reqwest::StatusCode, Value) {
    let mut request = reqwest::Client::new()
        .request(method, format!("{world_base}{path}"))
        .bearer_auth(key);
    if let Some(body) = body {
        request = request.json(&body);
    }
    let response = within(path, request.send()).await.expect("the request");
    let status = response.status();
    let text = response.text().await.expect("the body");
    let body = serde_json::from_str(&text).unwrap_or(Value::String(text));
    (status, body)
}

/// Sets up the server, the buckets, the stores, the users and the catalogs.
/// `None` when no S3 server is configured.
async fn world() -> Option<World> {
    let minio = Minio::from_env()?;
    // Names of this run's own: the server may be shared, and buckets of an
    // earlier run must not be mistaken for these.
    let tag = Uuid::new_v4().simple().to_string();
    let default_bucket = format!("e2e-{}-default", &tag[..12]);
    let acme_bucket = format!("e2e-{}-acme", &tag[..12]);
    minio.create_versioned(&default_bucket).await;
    minio.create_versioned(&acme_bucket).await;

    // Team A's bucket is reached through a proxy, so the test can take it
    // away without touching the S3 server.
    let target = Url::parse(&minio.endpoint).expect("the endpoint");
    let proxy = StoreProxy::start(format!(
        "{}:{}",
        target.host_str().expect("a host"),
        target.port_or_known_default().expect("a port")
    ))
    .await;
    let acme_endpoint = format!("http://127.0.0.1:{}", proxy.port);

    let dir = tempfile::tempdir().expect("a directory");
    let settings = config(dir.path(), &minio, &default_bucket, DownloadMode::Presign);
    let server = within(
        "the server",
        Box::pin(TestServer::start_with(vec![], move |_| settings)),
    )
    .await;
    let pool = &server.db.pool;
    let actor = AuditActor::cli();

    // The users: two owners, and an operator.
    create_user(&server, "alice", "alice@example.com").await;
    create_user(&server, "bob", "bob@example.com").await;
    applied(&server.app, async {
        users::create(
            pool,
            &NewUser {
                name: "staff",
                display_name: &DisplayName::default(),
            },
            &actor,
            Utc::now(),
        )
        .await
        .expect("create the operator");
        users::set_admin(
            pool,
            "staff",
            AdminChange {
                on: true,
                allow_last: false,
            },
            &actor,
            Utc::now(),
        )
        .await
        .expect("make the operator an admin");
    })
    .await;
    let staff_key = key_of(&server, "staff", Access::Admin, &[]).await;

    // Team A's store `store-a`, on a database of its own, with the bucket
    // `acme` (through the proxy); team A's personal team is pinned to it.
    let database = server.db.extra_store_database("a").await;
    let options = pool.connect_options();
    let store = StoreName::parse("store-a").expect("a store name");
    let row = StoreRow {
        name: store.clone(),
        location: StoreLocation::Host {
            host: options.get_host().to_string(),
            port: options.get_port(),
            database,
            credential_kind: CredentialKind::Env,
            credential_ref: STORE_PASSWORD_VAR.to_string(),
        },
    };
    within(
        "adding the store",
        store_rows::add(pool, server.app.stores(), row, &actor, Utc::now()),
    )
    .await
    .expect("add the store");
    let (status, body) = api(
        &server.base,
        &staff_key,
        reqwest::Method::POST,
        "/api/v1/buckets",
        Some(json!({
            "name": "acme", "backend": "s3", "bucket": acme_bucket,
            "region": "us-east-1", "endpoint": acme_endpoint,
            "force_path_style": true, "download": "presign", "credential": CREDENTIAL,
        })),
    )
    .await;
    assert_eq!(status, 201, "{body}");
    let (status, body) = api(
        &server.base,
        &staff_key,
        reqwest::Method::PUT,
        "/api/v1/stores/store-a/bucket",
        Some(json!({"bucket": "acme"})),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    applied(
        &server.app,
        teams::set_store(pool, "alice", Some(&store), &actor, Utc::now()),
    )
    .await
    .expect("pin team A to its store");

    // A catalog for each team, and an empty one each to import into.
    let mut teams = Vec::new();
    for (user, email, catalog, copy, bucket) in [
        (
            "alice",
            "alice@example.com",
            "alpha",
            "alpha-copy",
            &acme_bucket,
        ),
        (
            "bob",
            "bob@example.com",
            "beta",
            "beta-copy",
            &default_bucket,
        ),
    ] {
        let first = create_catalog(&server, catalog, user, true).await;
        let second = create_catalog(&server, copy, user, false).await;
        // The key reaches this team's two catalogs and no others.
        let key = key_of(
            &server,
            user,
            Access::Write,
            &[catalog.to_string(), copy.to_string()],
        )
        .await;
        teams.push(Team {
            user,
            email: email.to_string(),
            key,
            catalog,
            copy,
            bucket: bucket.clone(),
            ids: vec![first, second],
            shared_digest: hex_digest(&shared_bytes()),
            notes_digest: hex_digest(notes_text(catalog).as_bytes()),
        });
    }
    // The team A catalog's bucket was recorded when it was created.
    let recorded: String = sqlx::query_scalar("SELECT bucket FROM catalogs WHERE name = 'alpha'")
        .fetch_one(pool)
        .await
        .expect("alpha's bucket");
    assert_eq!(recorded, "acme");
    let recorded: String = sqlx::query_scalar("SELECT bucket FROM catalogs WHERE name = 'beta'")
        .fetch_one(pool)
        .await
        .expect("beta's bucket");
    assert_eq!(recorded, "default");

    Some(World {
        server,
        minio,
        proxy,
        dir,
        default_bucket,
        acme_bucket,
        staff_key,
        acme_endpoint,
        teams,
    })
}

/// The text of the inline file in `catalog`: a word only attachments hold.
fn notes_text(catalog: &str) -> String {
    format!("pelican field notes for {catalog}\n")
}

/// The tool result's error kind, or panics if the call succeeded.
fn error_kind(result: &rmcp::model::CallToolResult) -> String {
    assert_eq!(
        result.is_error,
        Some(true),
        "expected a refusal: {result:?}"
    );
    result
        .structured_content
        .as_ref()
        .and_then(|body| body["error"].as_str())
        .unwrap_or("(no kind)")
        .to_string()
}

/// Sends `url` to the server's real address if it names `PUBLIC_URL`.
fn local(world: &World, url: &str) -> String {
    match url.strip_prefix(PUBLIC_URL) {
        Some(rest) => format!("{}{rest}", world.server.base),
        None => url.to_string(),
    }
}

/// Fetches `url` (rewritten by [`local`]).
async fn fetch(
    world: &World,
    url: &str,
) -> (reqwest::StatusCode, reqwest::header::HeaderMap, Bytes) {
    let response = within(
        "a download",
        reqwest::Client::new().get(local(world, url)).send(),
    )
    .await
    .expect("the download");
    let (status, headers) = (response.status(), response.headers().clone());
    let bytes = response.bytes().await.expect("the bytes");
    (status, headers, bytes)
}

/// Opens a changeset in `catalog`, runs `stage` on its handle, and publishes.
async fn publish_with<F, Fut>(client: &Client, catalog: &str, message: &str, stage: F)
where
    F: FnOnce(String) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let handle = open_changeset(client, Some(catalog)).await;
    stage(handle.clone()).await;
    let published = call(
        client,
        "publish",
        json!({"catalog": catalog, "changeset": handle, "message": message}),
    )
    .await;
    assert_eq!(structured(&published)["published"], true, "{published:?}");
}

/// Attaches `shared.bin` with a real `PUT` and `notes.txt` inline to
/// `note.md`, and publishes.
async fn attach_and_publish(world: &World, client: &Client, team: &Team) {
    let catalog = team.catalog;
    publish_with(client, catalog, "Attach two files", |handle| async move {
        let link = call(
            client,
            "attach",
            json!({"catalog": catalog, "changeset": handle, "concept": "/note.md",
                   "filename": "shared.bin", "media_type": "application/octet-stream"}),
        )
        .await;
        let url = structured(&link)["upload_url"]
            .as_str()
            .expect("an upload url")
            .to_string();
        assert!(url.starts_with(PUBLIC_URL), "{url}");
        let uploaded = within(
            "the upload",
            reqwest::Client::new()
                .put(local(world, &url))
                .body(shared_bytes())
                .send(),
        )
        .await
        .expect("the upload");
        let status = uploaded.status();
        assert!(
            status.is_success(),
            "{status}: {}",
            uploaded.text().await.unwrap_or_default()
        );

        let inline = call(
            client,
            "attach_inline",
            json!({"catalog": catalog, "changeset": handle, "concept": "/note.md",
                   "filename": "notes.txt", "text": notes_text(catalog)}),
        )
        .await;
        assert_eq!(
            structured(&inline)["sha256"],
            team.notes_digest.as_str(),
            "{inline:?}"
        );
    })
    .await;
}

/// The `get_attachment` answer for `path` in `catalog`, once its link is in
/// the wanted mode: a change to a bucket reaches the server through its
/// change feed a moment after the API answers.
async fn link(client: &Client, catalog: &str, path: &str, proxy: bool) -> Value {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let result = call(
            client,
            "get_attachment",
            json!({"catalog": catalog, "path": path}),
        )
        .await;
        let answer = structured(&result).clone();
        let url = answer["download_url"].as_str().expect("a download url");
        if url.starts_with(&format!("{PUBLIC_URL}/attachments/download/")) == proxy {
            return answer;
        }
        assert!(
            Instant::now() < deadline,
            "the link never switched to proxy={proxy}: {url}"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// Downloads both of `team`'s files in `catalog` and compares the bytes.
async fn download_both(
    world: &World,
    client: &Client,
    team: &Team,
    catalog: &str,
    base: &str,
    proxy: bool,
) {
    let shared = link(client, catalog, &format!("{base}.files/shared.bin"), proxy).await;
    assert_eq!(shared["sha256"], team.shared_digest.as_str());
    assert_eq!(shared["size"], SHARED_SIZE);
    let url = shared["download_url"].as_str().expect("a url");
    if !proxy {
        let own = if team.catalog == "alpha" {
            &world.acme_endpoint
        } else {
            &world.minio.endpoint
        };
        assert!(
            url.starts_with(own.as_str()),
            "a presigned link names its bucket's endpoint: {url}"
        );
    }
    let (status, headers, bytes) = fetch(world, url).await;
    assert_eq!(status, 200, "{catalog} {url}");
    assert_eq!(
        &bytes[..],
        &shared_bytes()[..],
        "the uploaded bytes come back"
    );
    if proxy {
        let disposition = headers
            .get("content-disposition")
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default();
        assert!(disposition.starts_with("attachment"), "{disposition}");
    }

    let notes = link(client, catalog, &format!("{base}.files/notes.txt"), proxy).await;
    assert_eq!(notes["sha256"], team.notes_digest.as_str());
    let (status, _, bytes) = fetch(world, notes["download_url"].as_str().expect("a url")).await;
    assert_eq!(status, 200);
    assert_eq!(&bytes[..], notes_text(team.catalog).as_bytes());
}

/// A search over the attachment text finds the inline file of `catalog` and
/// nothing is a concept hit.
async fn search_attachments(client: &Client, catalog: &str) {
    let result = call(
        client,
        "search",
        json!({"query": "pelican", "catalogs": [catalog], "attachments": true}),
    )
    .await;
    let body = structured(&result);
    assert_eq!(body["hits"].as_array().map(Vec::len), Some(0), "{body}");
    let found: Vec<&str> = body["attachments"]
        .as_array()
        .expect("attachment hits")
        .iter()
        .filter_map(|hit| hit["path"].as_str())
        .collect();
    assert_eq!(found, ["/note.files/notes.txt"], "{body}");
}

/// The oldest revision `history` lists for `path`.
async fn first_revision(client: &Client, catalog: &str, path: &str) -> i64 {
    let history = call(client, "history", json!({"catalog": catalog, "path": path})).await;
    structured(&history)["revisions"]
        .as_array()
        .expect("revisions")
        .last()
        .expect("a revision")["revision"]
        .as_i64()
        .expect("a number")
}

/// Moves `note.md` to `guides/note.md` and reverts the move.
async fn move_and_revert(world: &World, client: &Client, team: &Team) {
    let catalog = team.catalog;
    let paths = [
        "/note.md",
        "/note.files/shared.bin",
        "/note.files/notes.txt",
    ];
    let mut firsts = Vec::new();
    for path in paths {
        firsts.push(first_revision(client, catalog, path).await);
    }

    publish_with(client, catalog, "Move the note", |handle| async move {
        let moved = call(
            client,
            "move_concept",
            json!({"catalog": catalog, "changeset": handle, "old": "/note", "new": "/guides/note"}),
        )
        .await;
        structured(&moved);
    })
    .await;
    // The bytes follow the concept, untouched.
    download_both(world, client, team, catalog, "/guides/note", true).await;
    let gone = call(
        client,
        "get_attachment",
        json!({"catalog": catalog, "path": "/note.files/shared.bin"}),
    )
    .await;
    assert_eq!(error_kind(&gone), "NotFound");

    publish_with(client, catalog, "Undo the move", |handle| async move {
        for (path, revision) in paths.iter().zip(&firsts) {
            let reverted = call(
                client,
                "revert",
                json!({"catalog": catalog, "changeset": handle, "path": path, "revision": revision}),
            )
            .await;
            structured(&reverted);
        }
    })
    .await;
    download_both(world, client, team, catalog, "/note", true).await;
}

/// Exports `team`'s catalog and imports the archive into its empty copy.
async fn export_and_import(world: &World, client: &Client, team: &Team) {
    let exported = within(
        "the export",
        reqwest::Client::new()
            .get(format!(
                "{}/catalogs/{}/export",
                world.server.base, team.catalog
            ))
            .bearer_auth(&team.key)
            .send(),
    )
    .await
    .expect("export");
    assert_eq!(exported.status(), 200);
    let archive = exported.bytes().await.expect("the archive");
    assert!(
        archive.len() > 2 * SHARED_SIZE / 3,
        "the archive carries the bytes, not only the manifests: {} bytes",
        archive.len()
    );

    let imported = within(
        "the import",
        reqwest::Client::new()
            .post(format!(
                "{}/catalogs/{}/import?replace=true",
                world.server.base, team.copy
            ))
            .bearer_auth(&team.key)
            .body(archive)
            .send(),
    )
    .await
    .expect("import");
    let status = imported.status();
    assert_eq!(status, 200, "{}", imported.text().await.unwrap_or_default());

    download_both(world, client, team, team.copy, "/note", true).await;
}

/// The id a bucket key belongs to: `catalogs/<id>/sha256/<digest>`.
fn catalog_of(key: &str) -> i64 {
    key.strip_prefix("catalogs/")
        .and_then(|rest| rest.split('/').next())
        .and_then(|id| id.parse().ok())
        .unwrap_or_else(|| panic!("an object outside any catalog: {key}"))
}

/// Every object of a team's catalogs is in the team's bucket, and none of
/// them is in the other team's.
async fn assert_placement(world: &World) {
    for team in &world.teams {
        let own = world.minio.keys(&team.bucket).await;
        assert!(own.len() >= 4, "two files in each of two catalogs: {own:?}");
        let mine: BTreeSet<i64> = team.ids.iter().copied().collect();
        let found: BTreeSet<i64> = own.iter().map(|key| catalog_of(key)).collect();
        assert_eq!(
            found, mine,
            "{}'s bucket holds only {}'s catalogs",
            team.bucket, team.user
        );
    }
}

/// The owner purges the inline file: the bytes and their versions go, the
/// manifest answers as purged, and the copy's own object stays.
async fn owner_purge(world: &World, client: &Client, other: &Client, team: &Team) {
    let catalog = team.catalog;
    // Another team's owner cannot reach this catalog at all.
    let refused = call(
        other,
        "purge_attachment",
        json!({"catalog": catalog, "path": "/note.files/notes.txt", "sha256": team.notes_digest}),
    )
    .await;
    assert_eq!(refused.is_error, Some(true), "{refused:?}");

    let purged = call(
        client,
        "purge_attachment",
        json!({"catalog": catalog, "path": "/note.files/notes.txt", "sha256": team.notes_digest}),
    )
    .await;
    structured(&purged);

    let read = call(
        client,
        "get_attachment",
        json!({"catalog": catalog, "path": "/note.files/notes.txt"}),
    )
    .await;
    assert_eq!(error_kind(&read), "AttachmentPurged");
    // The same bytes are refused for the purge hold, in a new changeset, and
    // no object is written at the content key.
    let handle = open_changeset(client, Some(catalog)).await;
    let again = call(
        client,
        "attach_inline",
        json!({"catalog": catalog, "changeset": handle, "concept": "/note.md",
               "filename": "again.txt", "text": notes_text(catalog)}),
    )
    .await;
    assert_eq!(again.is_error, Some(true), "{again:?}");
    assert!(
        format!("{again:?}").contains("this content was purged recently; try again after"),
        "{again:?}"
    );
    let key_in = |id: i64| format!("catalogs/{id}/sha256/{}", team.notes_digest);
    let versions = world.minio.versions(&team.bucket).await;
    assert!(
        versions.iter().all(|(key, _)| *key != key_in(team.ids[0])),
        "no version of the purged object remains: {versions:?}"
    );
    assert!(
        versions.iter().any(|(key, _)| *key == key_in(team.ids[1])),
        "the import's own copy is another object"
    );
    let still = link(client, team.copy, "/note.files/notes.txt", true).await;
    assert_eq!(still["sha256"], team.notes_digest.as_str());
}

/// The mail rows an operator's purge queued: `(recipient, text)`.
async fn purge_mail(world: &World) -> Vec<(String, String)> {
    sqlx::query_as(
        "SELECT convert_from(job, 'UTF8')::jsonb -> 'mail' ->> 'to', \
                convert_from(job, 'UTF8')::jsonb -> 'mail' ->> 'text' \
         FROM apalis.jobs \
         WHERE convert_from(job, 'UTF8')::jsonb -> 'mail' ->> 'subject' LIKE $1",
    )
    .bind(PURGE_MAIL)
    .fetch_all(&world.server.db.pool)
    .await
    .expect("the queued mail")
}

#[tokio::test(flavor = "multi_thread")]
async fn attachments_work_end_to_end_across_two_buckets_and_survive_a_lost_one() {
    // Boxed: the scenario's future is large, and a test thread's stack is small.
    Box::pin(scenario()).await;
}

/// The whole scenario.
async fn scenario() {
    let Some(mut world) = within("the world", Box::pin(world())).await else {
        return;
    };
    let (alice_team, bob_team) = (0, 1);

    // Presign mode: attach, publish, search, download.
    let mut clients = Vec::new();
    for team in &world.teams {
        clients.push(
            within("a client", world.server.client(&team.key, None))
                .await
                .expect("connect"),
        );
    }
    for (team, client) in world.teams.iter().zip(&clients) {
        within("attach", Box::pin(attach_and_publish(&world, client, team))).await;
        within("search", search_attachments(client, team.catalog)).await;
        within(
            "presigned downloads",
            download_both(&world, client, team, team.catalog, "/note", false),
        )
        .await;
        // The concept lists its attached files.
        let concept = call(
            client,
            "get_concept",
            json!({"catalog": team.catalog, "path": "/note.md"}),
        )
        .await;
        let listed = structured(&concept)["attachments"].to_string();
        assert!(
            listed.contains("shared.bin") && listed.contains("notes.txt"),
            "{listed}"
        );
    }
    // A user sees only their own team's catalogs.
    let hidden = call(
        &clients[alice_team],
        "get_attachment",
        json!({"catalog": "beta", "path": "/note.files/shared.bin"}),
    )
    .await;
    assert_eq!(hidden.is_error, Some(true), "{hidden:?}");

    // Proxy mode: team A's bucket is switched through the API; team B's is
    // the configured `default`, which only the configuration changes, so the
    // server restarts with `download = "proxy"`.
    let (status, body) = api(
        &world.server.base,
        &world.staff_key,
        reqwest::Method::PUT,
        "/api/v1/buckets/acme",
        Some(json!({
            "backend": "s3", "bucket": world.acme_bucket, "region": "us-east-1",
            "endpoint": world.acme_endpoint, "force_path_style": true,
            "download": "proxy", "credential": CREDENTIAL,
        })),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    for client in clients.drain(..) {
        client.cancel().await.expect("close a client");
    }
    let proxy_config = config(
        world.dir.path(),
        &world.minio,
        &world.default_bucket,
        DownloadMode::Proxy,
    );
    within("the restart", world.server.restart(proxy_config)).await;
    for team in &world.teams {
        clients.push(
            within("a client", world.server.client(&team.key, None))
                .await
                .expect("connect"),
        );
    }

    for (team, client) in world.teams.iter().zip(&clients) {
        within(
            "proxied downloads",
            download_both(&world, client, team, team.catalog, "/note", true),
        )
        .await;
        within(
            "move and revert",
            Box::pin(move_and_revert(&world, client, team)),
        )
        .await;
        within(
            "export and import",
            Box::pin(export_and_import(&world, client, team)),
        )
        .await;
    }

    within("placement", assert_placement(&world)).await;
    within(
        "A purges",
        Box::pin(owner_purge(
            &world,
            &clients[alice_team],
            &clients[bob_team],
            &world.teams[alice_team],
        )),
    )
    .await;
    within(
        "B purges",
        Box::pin(owner_purge(
            &world,
            &clients[bob_team],
            &clients[alice_team],
            &world.teams[bob_team],
        )),
    )
    .await;

    // The operator purges the file both teams attached, in all four catalogs.
    let before = purge_mail(&world).await.len();
    let mut issued = Vec::new();
    for (team, client) in world.teams.iter().zip(&clients) {
        let answer = link(client, team.catalog, "/note.files/shared.bin", true).await;
        issued.push(answer["download_url"].as_str().expect("a url").to_string());
    }
    let (status, outcome) = api(
        &world.server.base,
        &world.staff_key,
        reqwest::Method::POST,
        "/api/v1/attachments/purge",
        Some(json!({"reason": "court order 7", "sha256": world.teams[0].shared_digest})),
    )
    .await;
    assert_eq!(status, 200, "{outcome}");
    assert_eq!(outcome["completed"], true, "{outcome}");
    assert_eq!(outcome["catalog_count"], 4, "{outcome}");

    for (team, client) in world.teams.iter().zip(&clients) {
        for catalog in [team.catalog, team.copy] {
            let read = call(
                client,
                "get_attachment",
                json!({"catalog": catalog, "path": "/note.files/shared.bin"}),
            )
            .await;
            assert_eq!(error_kind(&read), "AttachmentPurged", "{catalog}");
        }
        // The other file of the copy is untouched.
        let notes = link(client, team.copy, "/guides/note.files/notes.txt", true).await;
        assert_eq!(notes["sha256"], team.notes_digest.as_str());
    }
    // A proxied link issued before the purge answers 410.
    for url in &issued {
        let (status, _, _) = fetch(&world, url).await;
        assert_eq!(status, 410, "{url}");
    }
    // No version of the digest remains in either bucket.
    for bucket in [&world.default_bucket, &world.acme_bucket] {
        let versions = world.minio.versions(bucket).await;
        let left: Vec<&(String, String)> = versions
            .iter()
            .filter(|(key, _)| key.ends_with(&world.teams[0].shared_digest))
            .collect();
        assert!(left.is_empty(), "{bucket}: {left:?}");
    }
    // Both owners of each catalog are mailed, once per catalog.
    let mails = purge_mail(&world).await;
    assert_eq!(mails.len() - before, 4, "{mails:?}");
    for team in &world.teams {
        let to_team = mails.iter().filter(|(to, _)| *to == team.email).count();
        assert_eq!(to_team, 2, "{}: {mails:?}", team.email);
    }
    assert!(mails.iter().all(|(_, text)| text.contains("court order 7")));

    // Team A's bucket goes away: the proxy stops, and the server restarts, so
    // nothing it holds in memory helps.
    for client in clients.drain(..) {
        client.cancel().await.expect("close a client");
    }
    let World {
        mut server,
        minio,
        proxy,
        dir,
        default_bucket,
        acme_bucket,
        teams,
        ..
    } = world;
    let proxy_config = config(dir.path(), &minio, &default_bucket, DownloadMode::Proxy);
    within("the second restart", server.restart(proxy_config)).await;
    proxy.stop().await;
    let alice = within("a client", server.client(&teams[0].key, None))
        .await
        .expect("connect");
    let bob = within("a client", server.client(&teams[1].key, None))
        .await
        .expect("connect");

    // Attachment calls for team A say the attachments are unavailable ...
    // (A link is signed without asking the bucket, and an inline read comes
    // from the text captured at upload, so the download itself is the call
    // that meets the lost bucket.)
    let notes = call(
        &alice,
        "get_attachment",
        json!({"catalog": "alpha-copy", "path": "/guides/note.files/notes.txt"}),
    )
    .await;
    let url = structured(&notes)["download_url"]
        .as_str()
        .expect("a url")
        .replacen(PUBLIC_URL, &server.base, 1);
    let download = within("A's download", reqwest::Client::new().get(url).send())
        .await
        .expect("the download");
    assert_eq!(download.status(), 503);
    let body: Value = download.json().await.expect("an error body");
    assert_eq!(body["error"], "AttachmentsUnavailable", "{body}");
    let handle = open_changeset(&alice, Some("alpha")).await;
    let attach = call(
        &alice,
        "attach_inline",
        json!({"catalog": "alpha", "changeset": handle, "concept": "/note.md",
               "filename": "more.txt", "text": "more"}),
    )
    .await;
    assert_eq!(error_kind(&attach), "AttachmentsUnavailable");
    // ... while concept reads and writes carry on.
    let concept = call(
        &alice,
        "get_concept",
        json!({"catalog": "alpha", "path": "/note.md"}),
    )
    .await;
    assert!(structured(&concept)["attachments"]
        .to_string()
        .contains("notes.txt"));
    let writer = &alice;
    publish_with(writer, "alpha", "Edit the note", |handle| async move {
        let edited = call(
            writer,
            "edit_document",
            json!({"catalog": "alpha", "changeset": handle, "path": "/note.md",
                   "old_str": "The body.", "new_str": "The body, edited."}),
        )
        .await;
        structured(&edited);
    })
    .await;
    // Team B's bucket does not depend on A's.
    let notes = link(&bob, "beta-copy", "/guides/note.files/notes.txt", true).await;
    let url = notes["download_url"].as_str().expect("a url");
    let response = within(
        "B's download",
        reqwest::Client::new()
            .get(url.replacen(PUBLIC_URL, &server.base, 1))
            .send(),
    )
    .await
    .expect("download");
    assert_eq!(response.status(), 200);
    let bytes = response.bytes().await.expect("bytes");
    assert_eq!(&bytes[..], notes_text("beta").as_bytes());
    let handle = open_changeset(&bob, Some("beta")).await;
    let attach = call(
        &bob,
        "attach_inline",
        json!({"catalog": "beta", "changeset": handle, "concept": "/note.md",
               "filename": "more.txt", "text": "more"}),
    )
    .await;
    structured(&attach);

    alice.cancel().await.expect("close a client");
    bob.cancel().await.expect("close a client");
    for bucket in [&default_bucket, &acme_bucket] {
        minio.remove(bucket).await;
    }
}
