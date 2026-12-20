//! Tests of reading a document as it was at a revision (issue #1687) or at a
//! time (issue #1694): `revision` and `at` on `get_concept`, `read_document`
//! and the REST document routes, a property test that every published
//! revision reads back as stored (issue #1696), and the fallback through a
//! read set of several catalogs.

use crate::config::Config;
use crate::db::TEST_USER;
use crate::error::OkfError;
use crate::http::api::testing::{Browser, Payload};
use crate::mcp::changesets::{publish, PublishParams};
use crate::mcp::context::ToolContext;
use crate::mcp::documents::{get_concept, read_document, GetConceptParams, ReadDocumentParams};
use crate::mcp::restructure::{delete_concept, DeleteConceptParams};
use crate::mcp::testing::{app_with, context, open, principal_as, store_key, TestApp};
use crate::mcp::writes::{replace_body, set_frontmatter, ReplaceBodyParams, SetFrontmatterParams};
use crate::store::keys::Access;
use chrono::{DateTime, Duration, TimeZone, Utc};

/// A concept with frontmatter and a body of `body`.
fn note(body: &str) -> String {
    format!("---\ntype: Note\ntitle: T\ndescription: A note.\n---\n{body}\n")
}

/// A catalog with one note, an index and a log.
async fn pg() -> TestApp {
    let a = note("# v1");
    let test = app_with(
        &[(
            "pg",
            &[
                ("a.md", a.as_str()),
                ("index.md", "# PG\n"),
                ("log.md", "# Log\n"),
            ],
        )],
        Config::default(),
    )
    .await;
    store_key(&test, "writer-a").await;
    test
}

/// A writer's new connection (its key is stored by [`pg`]). A context pins
/// the snapshot it first reads, so a test that reads again after a publish
/// takes a new one.
async fn writer(test: &TestApp, key_id: &str, default: &str) -> ToolContext {
    context(
        test,
        principal_as(key_id, Access::Write, &[], Some(default)),
        None,
    )
}

/// Publishes `body` as `path`'s body, in a changeset of its own.
async fn publish_body(ctx: &ToolContext, path: &str, body: &str) {
    let handle = open(ctx).await;
    replace_body(
        ctx,
        ReplaceBodyParams {
            path: path.to_string(),
            body: body.to_string(),
            expected_revision: None,
            changeset: handle.clone(),
        },
    )
    .await
    .unwrap();
    publish_handle(ctx, &handle).await;
}

/// Publishes `handle`.
async fn publish_handle(ctx: &ToolContext, handle: &str) {
    publish(
        ctx,
        PublishParams {
            message: "test".to_string(),
            changeset: handle.to_string(),
            override_lint: false,
        },
    )
    .await
    .unwrap();
}

/// `get_concept`'s arguments for `path` at `revision`, with `raw`.
fn at(path: &str, revision: Option<i32>) -> GetConceptParams {
    GetConceptParams {
        at: None,
        path: path.to_string(),
        catalog: None,
        links: false,
        raw: true,
        section: None,
        full: false,
        changeset: None,
        revision,
    }
}

/// `read_document`'s arguments for `path` at `revision`.
fn document_at(path: &str, revision: Option<i32>) -> ReadDocumentParams {
    ReadDocumentParams {
        at: None,
        path: Some(path.to_string()),
        catalog: None,
        changeset: None,
        revision,
    }
}

/// `get_concept`'s arguments for `path` at the time `time`, with `raw`.
fn at_time(path: &str, time: DateTime<Utc>) -> GetConceptParams {
    let mut params = at(path, None);
    params.at = Some(time.to_rfc3339());
    params
}

/// `read_document`'s arguments for `path` at the time `time`.
fn document_at_time(path: &str, time: DateTime<Utc>) -> ReadDocumentParams {
    let mut params = document_at(path, None);
    params.at = Some(time.to_rfc3339());
    params
}

/// The time revision `n` is made to have by [`stamp_times`].
fn stamped(n: i32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2030, 1, 1, 0, 0, 0).unwrap() + Duration::hours(i64::from(n))
}

/// Gives every revision in `catalog` the time [`stamped`] names for its
/// number, so a test can pick a time between two of them without sleeping
/// or depending on the server clock.
async fn stamp_times(test: &TestApp, catalog: &str) {
    // The catalog's id is in the accounts database; its revisions are in the
    // store's, which is another database in some test layouts.
    let catalog_id: i64 = sqlx::query_scalar("SELECT id FROM catalogs WHERE name = $1")
        .bind(catalog)
        .fetch_one(test.app.accounts().executor())
        .await
        .expect("find the catalog");
    let pool = crate::db::store_pool(test.app.accounts().executor());
    sqlx::query(
        "UPDATE revisions SET created_at = $1 + revision * interval '1 hour' \
         WHERE catalog_id = $2",
    )
    .bind(stamped(0))
    .bind(catalog_id)
    .execute(&pool)
    .await
    .expect("stamp the revisions");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_concept_reads_back_as_stored_at_each_revision() {
    let test = pg().await;
    let ctx = writer(&test, "writer-a", "pg").await;
    publish_body(&ctx, "a.md", "# v2\n").await;
    let ctx = writer(&test, "writer-a", "pg").await;

    let first = get_concept(&ctx, at("a.md", Some(1))).await.unwrap();
    let second = get_concept(&ctx, at("/a", Some(2))).await.unwrap();
    let current = get_concept(&ctx, at("a.md", None)).await.unwrap();

    assert_eq!(first.revision, Some(1));
    assert_eq!(first.raw.as_deref(), Some(note("# v1").as_str()));
    // The frontmatter is parsed as for a current read.
    assert_eq!(first.frontmatter["title"], "T");
    assert_eq!(first.title.as_deref(), Some("T"));
    assert_eq!(first.path, "/a.md");
    assert_eq!(first.catalog, "pg");
    assert_eq!(second.revision, Some(2));
    assert!(second.body.as_deref().unwrap().contains("# v2"));
    // An older revision differs from the current one, which is revision 2.
    assert_eq!(current.revision, Some(2));
    assert_eq!(current.raw, second.raw);
    assert_ne!(first.raw, current.raw);
}

#[tokio::test(flavor = "multi_thread")]
async fn read_document_reads_a_revision_and_keeps_its_path_restriction() {
    let test = pg().await;
    let ctx = writer(&test, "writer-a", "pg").await;

    let index = read_document(&ctx, document_at("/index.md", Some(1)))
        .await
        .unwrap();
    let wrong_kind = read_document(&ctx, document_at("a.md", Some(1)))
        .await
        .unwrap_err();
    let missing = read_document(&ctx, document_at("/log.md", Some(7)))
        .await
        .unwrap_err();

    assert_eq!(index.revision, Some(1));
    assert!(index.text.contains("# Catalog"), "{}", index.text);
    assert_eq!(index.path, "/index.md");
    assert!(matches!(wrong_kind, OkfError::InvalidPath { .. }));
    assert!(matches!(
        missing,
        OkfError::RevisionNotFound { revision: 7, .. }
    ));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_missing_revision_a_delete_and_a_new_path_are_not_found() {
    let test = pg().await;
    let ctx = writer(&test, "writer-a", "pg").await;
    let handle = open(&ctx).await;
    delete_concept(
        &ctx,
        DeleteConceptParams {
            path: "/a.md".to_string(),
            expected_revision: None,
            changeset: handle.clone(),
        },
    )
    .await
    .unwrap();
    publish_handle(&ctx, &handle).await;
    let ctx = writer(&test, "writer-a", "pg").await;

    let deleted = get_concept(&ctx, at("a.md", Some(2))).await.unwrap_err();
    let absent = get_concept(&ctx, at("a.md", Some(9))).await.unwrap_err();
    let never = get_concept(&ctx, at("nowhere.md", Some(1)))
        .await
        .unwrap_err();
    let before_delete = get_concept(&ctx, at("a.md", Some(1))).await.unwrap();

    for (error, path, revision) in [
        (deleted, "/a.md", 2),
        (absent, "/a.md", 9),
        (never, "/nowhere.md", 1),
    ] {
        match error {
            OkfError::RevisionNotFound {
                path: got,
                revision: n,
            } => {
                assert_eq!((got.as_str(), n), (path, revision));
            }
            other => panic!("{other:?}"),
        }
    }
    assert_eq!(before_delete.raw.as_deref(), Some(note("# v1").as_str()));
}

#[tokio::test(flavor = "multi_thread")]
async fn revision_cannot_be_combined_with_a_changeset_or_links() {
    let test = pg().await;
    let ctx = writer(&test, "writer-a", "pg").await;
    let handle = open(&ctx).await;

    let mut with_changeset = at("a.md", Some(1));
    with_changeset.changeset = Some(handle.clone());
    let mut with_links = at("a.md", Some(1));
    with_links.links = true;
    let mut document = document_at("index.md", Some(1));
    document.changeset = Some(handle);

    let errors = [
        get_concept(&ctx, with_changeset).await.unwrap_err(),
        get_concept(&ctx, with_links).await.unwrap_err(),
        read_document(&ctx, document).await.unwrap_err(),
    ];

    for error in errors {
        assert!(matches!(error, OkfError::Refused { .. }), "{error:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_rest_routes_read_a_revision() {
    let test = pg().await;
    let ctx = writer(&test, "writer-a", "pg").await;
    publish_body(&ctx, "a.md", "# v2\n").await;
    let mut browser = Browser::session_for(&test, TEST_USER).await;

    let concept = browser
        .send(
            &test,
            "GET",
            "/api/v1/catalogs/pg/concepts/a.md?revision=1&full=true",
            Payload::Empty,
        )
        .await;
    let document = browser
        .send(
            &test,
            "GET",
            "/api/v1/catalogs/pg/documents/index.md?revision=1",
            Payload::Empty,
        )
        .await;
    let missing = browser
        .send(
            &test,
            "GET",
            "/api/v1/catalogs/pg/concepts/a.md?revision=9",
            Payload::Empty,
        )
        .await;

    assert_eq!(concept.status, 200);
    assert_eq!(concept.json()["revision"], 1);
    assert_eq!(concept.json()["raw"], note("# v1"));
    assert_eq!(document.status, 200);
    assert_eq!(document.json()["revision"], 1);
    assert!(document.json()["text"]
        .as_str()
        .unwrap()
        .contains("# Catalog"));
    assert_eq!(missing.status, 404);
}

/// The cases share one database: starting one per case would take seconds each.
struct Shared {
    runtime: tokio::runtime::Runtime,
    test: TestApp,
}

static SHARED: std::sync::OnceLock<Shared> = std::sync::OnceLock::new();
static NEXT_CASE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// The shared app, started on first use.
fn shared() -> &'static Shared {
    SHARED.get_or_init(|| {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("a runtime");
        let test = runtime.block_on(pg());
        Shared { runtime, test }
    })
}

/// One revision of a case's concept: the frontmatter and body it is published with.
#[derive(Debug, Clone)]
struct Version {
    title: String,
    description: String,
    body: String,
}

/// Publishes each of `versions` in turn as the title, description and body of
/// a new concept (revision 1 is the first), then checks every revision reads
/// back exactly: the frontmatter it was stored with, not the current one.
async fn publish_and_read_back(test: &TestApp, case: usize, versions: &[Version]) {
    let path = format!("case{case}.md");
    let ctx = writer(test, "writer-a", "pg").await;
    let handle = open(&ctx).await;
    crate::mcp::writes::create_concept(
        &ctx,
        crate::mcp::writes::CreateConceptParams {
            path: format!("/{path}"),
            frontmatter: serde_json::json!({
                "type": "Note",
                "title": versions[0].title,
                "description": versions[0].description,
            })
            .as_object()
            .expect("an object")
            .clone(),
            body: format!("{}\n", versions[0].body),
            index_summary: Some("A case.".to_string()),
            index_section: None,
            folder_summary: None,
            by: None,
            changeset: handle.clone(),
        },
    )
    .await
    .unwrap();
    publish_handle(&ctx, &handle).await;
    for version in &versions[1..] {
        // One changeset, so one revision, changes all three at once.
        let ctx = writer(test, "writer-a", "pg").await;
        let handle = open(&ctx).await;
        for (key, value) in [
            ("title", &version.title),
            ("description", &version.description),
        ] {
            set_frontmatter(
                &ctx,
                SetFrontmatterParams {
                    path: path.clone(),
                    key: key.to_string(),
                    value: serde_json::json!(value),
                    expected_revision: None,
                    changeset: handle.clone(),
                },
            )
            .await
            .unwrap();
        }
        replace_body(
            &ctx,
            ReplaceBodyParams {
                path: path.clone(),
                body: format!("{}\n", version.body),
                expected_revision: None,
                changeset: handle.clone(),
            },
        )
        .await
        .unwrap();
        publish_handle(&ctx, &handle).await;
    }
    let reader = writer(test, "writer-a", "pg").await;
    for (index, version) in versions.iter().enumerate() {
        let revision = i32::try_from(index + 1).expect("a small revision");
        let read = get_concept(&reader, at(&path, Some(revision)))
            .await
            .unwrap();
        assert_eq!(read.revision, Some(revision));
        assert_eq!(read.frontmatter["title"], version.title.as_str());
        assert_eq!(
            read.frontmatter["description"],
            version.description.as_str()
        );
        assert_eq!(read.title.as_deref(), Some(version.title.as_str()));
        assert_eq!(
            read.body.as_deref(),
            Some(format!("{}\n", version.body).as_str())
        );
        let raw = read.raw.expect("raw");
        assert!(
            raw.contains(&format!("title: {}\n", version.title)),
            "{raw:?}"
        );
        assert!(
            raw.ends_with(&format!("---\n{}\n", version.body)),
            "{raw:?}"
        );
    }
    let past_the_end = i32::try_from(versions.len() + 1).expect("a small revision");
    let error = get_concept(&reader, at(&path, Some(past_the_end)))
        .await
        .unwrap_err();
    assert!(matches!(error, OkfError::RevisionNotFound { .. }));
}

/// Publishing a series of versions and reading every revision back returns
/// exactly what was stored for it, frontmatter included.
#[hegel::test(
    test_cases = 25,
    derandomize = true,
    suppress_health_check = [hegel::HealthCheck::TooSlow]
)]
fn every_published_revision_reads_back_as_stored(tc: hegel::TestCase) {
    use hegel::generators;
    let count = tc.draw(generators::integers::<usize>().min_value(1).max_value(5));
    let versions: Vec<Version> = (0..count)
        .map(|i| {
            let words = tc.draw(generators::integers::<u8>().max_value(6));
            // Plain words, so the YAML scalar needs no quoting; the number
            // makes each revision's title and description differ.
            let title_tag = tc.draw(generators::integers::<u8>());
            let description_tag = tc.draw(generators::integers::<u8>());
            Version {
                title: format!("Title {i} {title_tag}"),
                description: format!("Description {i} {description_tag}"),
                body: format!(
                    "# Rev {i}\n\n{}",
                    "word ".repeat(usize::from(words)).trim_end()
                ),
            }
        })
        .collect();
    let shared = shared();
    let case = NEXT_CASE.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    shared
        .runtime
        .block_on(publish_and_read_back(&shared.test, case, &versions));
}

/// A suspended catalog is refused a revision read as it is refused `history`.
#[tokio::test(flavor = "multi_thread")]
async fn a_suspended_catalog_refuses_a_revision_read_as_history_does() {
    let test = pg().await;
    crate::mcp::testing::suspend_catalogs(&test, &["pg"]).await;
    let ctx = writer(&test, "writer-a", "pg").await;

    let history = crate::mcp::history::history(
        &ctx,
        crate::mcp::history::HistoryParams {
            path: "a.md".to_string(),
            catalog: None,
            limit: None,
            user: None,
            since: None,
            before: None,
        },
    )
    .await
    .unwrap_err();
    let concept = get_concept(&ctx, at("a.md", Some(1))).await.unwrap_err();
    let document = read_document(&ctx, document_at("index.md", Some(1)))
        .await
        .unwrap_err();

    assert!(matches!(history, OkfError::Suspended { .. }), "{history:?}");
    assert_eq!(
        std::mem::discriminant(&history),
        std::mem::discriminant(&concept)
    );
    assert_eq!(
        std::mem::discriminant(&history),
        std::mem::discriminant(&document)
    );
}

/// Stored bytes that are not UTF-8 are refused by both tools, rather than
/// decoded lossily or reported missing. The normal write tools only store
/// text, so the fixture writes the revision straight into the table.
#[tokio::test(flavor = "multi_thread")]
async fn a_revision_that_is_not_text_is_refused() {
    let test = pg().await;
    let pool = crate::db::store_pool(test.app.accounts().executor());
    // A copy of each file's revision 1 as revision 100 (past any the fixture
    // wrote), with `0xff` (never valid UTF-8) for content.
    sqlx::query(
        "INSERT INTO revisions (catalog_id, path, revision, op, content, executable, actor, \
         message, created_at) \
         SELECT catalog_id, path, 100, 'update', $1, executable, actor, message, created_at \
         FROM revisions WHERE path IN ('a.md', 'index.md') AND revision = 1",
    )
    .bind(vec![0xff_u8, 0xfe])
    .execute(&pool)
    .await
    .expect("seed a non-text revision");
    let ctx = writer(&test, "writer-a", "pg").await;

    let concept = get_concept(&ctx, at("a.md", Some(100))).await.unwrap_err();
    let document = read_document(&ctx, document_at("/index.md", Some(100)))
        .await
        .unwrap_err();

    for error in [concept, document] {
        assert!(matches!(error, OkfError::Refused { .. }), "{error:?}");
    }
}

/// A revision read of `get_concept` refuses an index, log or AGENTS.md as a
/// current read does: they are read with `read_document`.
#[tokio::test(flavor = "multi_thread")]
async fn get_concept_at_a_revision_refuses_a_document_that_is_not_a_concept() {
    let test = pg().await;
    let ctx = writer(&test, "writer-a", "pg").await;

    let at_revision = get_concept(&ctx, at("/index.md", Some(1)))
        .await
        .unwrap_err();
    let current = get_concept(&ctx, at("/index.md", None)).await.unwrap_err();

    assert!(
        matches!(at_revision, OkfError::InvalidPath { .. }),
        "{at_revision:?}"
    );
    assert_eq!(
        std::mem::discriminant(&at_revision),
        std::mem::discriminant(&current)
    );
}

/// Publishes `v2` over `a.md` and stamps the revisions, so revision 1 is at
/// `stamped(1)` and revision 2 at `stamped(2)`.
async fn two_stamped_revisions() -> TestApp {
    let test = pg().await;
    let ctx = writer(&test, "writer-a", "pg").await;
    publish_body(&ctx, "a.md", "# v2\n").await;
    stamp_times(&test, "pg").await;
    test
}

#[tokio::test(flavor = "multi_thread")]
async fn at_reads_the_newest_revision_at_or_before_the_time() {
    let test = two_stamped_revisions().await;
    let ctx = writer(&test, "writer-a", "pg").await;

    let between = get_concept(&ctx, at_time("a.md", stamped(1) + Duration::minutes(30)))
        .await
        .unwrap();
    let exactly = get_concept(&ctx, at_time("/a", stamped(2))).await.unwrap();
    let after = get_concept(&ctx, at_time("a.md", stamped(2) + Duration::days(365)))
        .await
        .unwrap();
    let document = read_document(
        &ctx,
        document_at_time("index.md", stamped(1) + Duration::minutes(30)),
    )
    .await
    .unwrap();

    assert_eq!(between.revision, Some(1));
    assert_eq!(between.raw.as_deref(), Some(note("# v1").as_str()));
    // A time equal to a revision's own reads that revision.
    assert_eq!(exactly.revision, Some(2));
    assert!(exactly.body.as_deref().unwrap().contains("# v2"));
    assert_eq!(after.revision, Some(2));
    assert_eq!(after.raw, exactly.raw);
    assert_eq!(document.revision, Some(1));
    assert!(document.text.contains("# Catalog"), "{}", document.text);
}

#[tokio::test(flavor = "multi_thread")]
async fn at_before_the_first_revision_or_after_a_delete_is_not_found() {
    let test = pg().await;
    let ctx = writer(&test, "writer-a", "pg").await;
    let handle = open(&ctx).await;
    delete_concept(
        &ctx,
        DeleteConceptParams {
            path: "/a.md".to_string(),
            expected_revision: None,
            changeset: handle.clone(),
        },
    )
    .await
    .unwrap();
    publish_handle(&ctx, &handle).await;
    stamp_times(&test, "pg").await;
    let ctx = writer(&test, "writer-a", "pg").await;

    let before_first = get_concept(&ctx, at_time("a.md", stamped(1) - Duration::seconds(1)))
        .await
        .unwrap_err();
    let after_delete = get_concept(&ctx, at_time("a.md", stamped(2) + Duration::minutes(1)))
        .await
        .unwrap_err();
    let never = get_concept(&ctx, at_time("nowhere.md", stamped(2)))
        .await
        .unwrap_err();
    let document = read_document(&ctx, document_at_time("log.md", stamped(0)))
        .await
        .unwrap_err();
    let before_delete = get_concept(&ctx, at_time("a.md", stamped(1) + Duration::minutes(1)))
        .await
        .unwrap();

    for (error, path, time) in [
        (before_first, "/a.md", stamped(1) - Duration::seconds(1)),
        (after_delete, "/a.md", stamped(2) + Duration::minutes(1)),
        (never, "/nowhere.md", stamped(2)),
        (document, "/log.md", stamped(0)),
    ] {
        match error {
            OkfError::NotFound { path: got } => {
                assert_eq!(got, format!("{path} (at {})", time.to_rfc3339()));
            }
            other => panic!("{other:?}"),
        }
    }
    assert_eq!(before_delete.revision, Some(1));
}

#[tokio::test(flavor = "multi_thread")]
async fn at_cannot_be_combined_and_must_be_a_time() {
    let test = two_stamped_revisions().await;
    let ctx = writer(&test, "writer-a", "pg").await;
    let handle = open(&ctx).await;
    let time = stamped(1);

    let mut with_revision = at_time("a.md", time);
    with_revision.revision = Some(1);
    let mut with_changeset = at_time("a.md", time);
    with_changeset.changeset = Some(handle.clone());
    let mut with_links = at_time("a.md", time);
    with_links.links = true;
    let mut not_a_time = at("a.md", None);
    not_a_time.at = Some("yesterday".to_string());
    let mut document_revision = document_at_time("index.md", time);
    document_revision.revision = Some(1);
    let mut document_changeset = document_at_time("index.md", time);
    document_changeset.changeset = Some(handle);

    let errors = [
        get_concept(&ctx, with_revision).await.unwrap_err(),
        get_concept(&ctx, with_changeset).await.unwrap_err(),
        get_concept(&ctx, with_links).await.unwrap_err(),
        get_concept(&ctx, not_a_time).await.unwrap_err(),
        read_document(&ctx, document_revision).await.unwrap_err(),
        read_document(&ctx, document_changeset).await.unwrap_err(),
    ];

    for error in errors {
        assert!(matches!(error, OkfError::Refused { .. }), "{error:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_rest_routes_read_at_a_time() {
    let test = two_stamped_revisions().await;
    let mut browser = Browser::session_for(&test, TEST_USER).await;
    // A time with no `+`, which a query string would read as a space.
    let between = (stamped(1) + Duration::minutes(30)).format("%Y-%m-%dT%H:%M:%SZ");
    let early = (stamped(1) - Duration::minutes(30)).format("%Y-%m-%dT%H:%M:%SZ");

    let concept = browser
        .send(
            &test,
            "GET",
            &format!("/api/v1/catalogs/pg/concepts/a.md?at={between}&full=true"),
            Payload::Empty,
        )
        .await;
    let document = browser
        .send(
            &test,
            "GET",
            &format!("/api/v1/catalogs/pg/documents/index.md?at={between}"),
            Payload::Empty,
        )
        .await;
    let missing = browser
        .send(
            &test,
            "GET",
            &format!("/api/v1/catalogs/pg/concepts/a.md?at={early}"),
            Payload::Empty,
        )
        .await;
    let bad = browser
        .send(
            &test,
            "GET",
            "/api/v1/catalogs/pg/concepts/a.md?at=yesterday",
            Payload::Empty,
        )
        .await;

    assert_eq!(concept.status, 200);
    assert_eq!(concept.json()["revision"], 1);
    assert_eq!(concept.json()["raw"], note("# v1"));
    assert_eq!(document.status, 200);
    assert_eq!(document.json()["revision"], 1);
    assert_eq!(missing.status, 404);
    assert!(bad.status.is_client_error(), "{}", bad.status);
}

/// Two catalogs, `first` without `late.md` and `second` holding it, and a
/// context reading both in that order.
async fn read_set_with_a_path_in_the_later_catalog() -> (TestApp, ToolContext) {
    let one = note("# one");
    let test = app_with(
        &[
            ("first", &[("index.md", "# First\n"), ("log.md", "# Log\n")]),
            (
                "second",
                &[
                    ("late.md", one.as_str()),
                    ("index.md", "# Second\n"),
                    ("log.md", "# Log\n"),
                ],
            ),
        ],
        Config::default(),
    )
    .await;
    store_key(&test, "writer-a").await;
    let in_second = writer(&test, "writer-a", "second").await;
    publish_body(&in_second, "late.md", "# two\n").await;
    stamp_times(&test, "second").await;
    stamp_times(&test, "first").await;
    let both = context(
        &test,
        principal_as("writer-a", Access::Write, &[], Some("first")),
        Some(&["first", "second"]),
    );
    (test, both)
}

/// A path that lives only in a later catalog is found there, at a revision
/// and at a time, as a current read finds it.
#[tokio::test(flavor = "multi_thread")]
async fn a_revision_read_falls_back_to_a_later_catalog_of_the_read_set() {
    let (_test, ctx) = read_set_with_a_path_in_the_later_catalog().await;

    let first_revision = get_concept(&ctx, at("late.md", Some(1))).await.unwrap();
    let second_revision = get_concept(&ctx, at("/late", Some(2))).await.unwrap();
    let at_between = get_concept(&ctx, at_time("late.md", stamped(1) + Duration::minutes(5)))
        .await
        .unwrap();
    let at_after = get_concept(&ctx, at_time("late.md", stamped(2) + Duration::minutes(5)))
        .await
        .unwrap();
    let document = read_document(&ctx, document_at("log.md", Some(1)))
        .await
        .unwrap();
    let missing = get_concept(&ctx, at("late.md", Some(3))).await.unwrap_err();
    let too_early = get_concept(&ctx, at_time("late.md", stamped(0)))
        .await
        .unwrap_err();
    let mut only_first = at("late.md", Some(1));
    only_first.catalog = Some("first".to_string());
    let not_in_first = get_concept(&ctx, only_first).await.unwrap_err();

    assert_eq!(first_revision.catalog, "second");
    assert_eq!(first_revision.raw.as_deref(), Some(note("# one").as_str()));
    assert_eq!(second_revision.catalog, "second");
    assert!(second_revision.body.as_deref().unwrap().contains("# two"));
    assert_eq!(at_between.catalog, "second");
    assert_eq!(at_between.revision, Some(1));
    assert_eq!(at_after.revision, Some(2));
    // `log.md` is in both catalogs; the first answers, as for a current read.
    assert_eq!(document.catalog, "first");
    assert!(matches!(missing, OkfError::RevisionNotFound { .. }));
    assert!(matches!(too_early, OkfError::NotFound { .. }));
    assert!(matches!(not_in_first, OkfError::RevisionNotFound { .. }));
}
