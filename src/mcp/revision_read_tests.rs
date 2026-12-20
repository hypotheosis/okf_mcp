//! Tests of reading a document as it was at a revision (issue #1687):
//! `revision` on `get_concept`, `read_document` and the REST document
//! routes, and a property test that every published revision reads back as
//! stored.

use crate::config::Config;
use crate::db::TEST_USER;
use crate::error::OkfError;
use crate::http::api::testing::{Browser, Payload};
use crate::mcp::changesets::{publish, PublishParams};
use crate::mcp::context::ToolContext;
use crate::mcp::documents::{get_concept, read_document, GetConceptParams, ReadDocumentParams};
use crate::mcp::restructure::{delete_concept, DeleteConceptParams};
use crate::mcp::testing::{app_with, context, open, principal_as, store_key, TestApp};
use crate::mcp::writes::{replace_body, ReplaceBodyParams};
use crate::store::keys::Access;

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
        path: Some(path.to_string()),
        catalog: None,
        changeset: None,
        revision,
    }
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

/// Publishes each of `bodies` in turn as the body of a new concept (revision
/// 1 is the first body), then checks every revision reads back exactly.
async fn publish_and_read_back(test: &TestApp, case: usize, bodies: &[String]) {
    let path = format!("case{case}.md");
    let ctx = writer(test, "writer-a", "pg").await;
    let handle = open(&ctx).await;
    crate::mcp::writes::create_concept(
        &ctx,
        crate::mcp::writes::CreateConceptParams {
            path: format!("/{path}"),
            frontmatter: serde_json::json!({"type": "Note", "title": "T", "description": "d"})
                .as_object()
                .expect("an object")
                .clone(),
            body: format!("{}\n", bodies[0]),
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
    for body in &bodies[1..] {
        publish_body(
            &writer(test, "writer-a", "pg").await,
            &path,
            &format!("{body}\n"),
        )
        .await;
    }
    let reader = writer(test, "writer-a", "pg").await;
    // What each revision is expected to hold, from the current text of the
    // concept as the next publish replaced only its body.
    for (index, body) in bodies.iter().enumerate() {
        let revision = i32::try_from(index + 1).expect("a small revision");
        let read = get_concept(&reader, at(&path, Some(revision)))
            .await
            .unwrap();
        assert_eq!(read.revision, Some(revision));
        assert_eq!(read.frontmatter["title"], "T");
        assert_eq!(read.body.as_deref(), Some(format!("{body}\n").as_str()));
        let raw = read.raw.expect("raw");
        assert!(raw.ends_with(&format!("---\n{body}\n")), "{raw:?}");
    }
    let past_the_end = i32::try_from(bodies.len() + 1).expect("a small revision");
    let error = get_concept(&reader, at(&path, Some(past_the_end)))
        .await
        .unwrap_err();
    assert!(matches!(error, OkfError::RevisionNotFound { .. }));
}

/// Publishing a series of bodies and reading every revision back returns
/// exactly what was stored for it, frontmatter included.
#[hegel::test(
    test_cases = 25,
    derandomize = true,
    suppress_health_check = [hegel::HealthCheck::TooSlow]
)]
fn every_published_revision_reads_back_as_stored(tc: hegel::TestCase) {
    use hegel::generators;
    let count = tc.draw(generators::integers::<usize>().min_value(1).max_value(5));
    let bodies: Vec<String> = (0..count)
        .map(|i| {
            let words = tc.draw(generators::integers::<u8>().max_value(6));
            format!(
                "# Rev {i}\n\n{}",
                "word ".repeat(usize::from(words)).trim_end()
            )
        })
        .collect();
    let shared = shared();
    let case = NEXT_CASE.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    shared
        .runtime
        .block_on(publish_and_read_back(&shared.test, case, &bodies));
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
