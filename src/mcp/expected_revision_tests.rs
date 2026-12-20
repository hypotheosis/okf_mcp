//! Tests of optimistic concurrency (issue #1677): `expected_revision` on the
//! write tools, `revision` on the reads, the create-if-absent form, and a
//! property test that two clients doing read, compute, write, publish never
//! lose an update.

use crate::config::Config;
use crate::error::{ConflictFile, OkfError};
use crate::mcp::changesets::{publish, PublishParams};
use crate::mcp::context::ToolContext;
use crate::mcp::documents::{get_concept, read_document, GetConceptParams, ReadDocumentParams};
use crate::mcp::restructure::{
    delete_concept, move_concept, DeleteConceptParams, MoveConceptParams,
};
use crate::mcp::testing::{app_with, changeset_row, context, open, principal_as, writer, TestApp};
use crate::mcp::writes::{
    create_concept, edit_document, replace_body, set_frontmatter, CreateConceptParams,
    EditDocumentParams, ReplaceBodyParams, SetFrontmatterParams,
};
use crate::store::changesets::{self, EntryRow};
use crate::store::keys::Access;
use crate::write::WriteReport;

/// A concept whose body is `body`.
fn note(body: &str) -> String {
    format!("---\ntype: Note\ntitle: T\ndescription: A note.\n---\n{body}\n")
}

/// A catalog with five notes (one per tool under test), an index and a log.
async fn pg() -> TestApp {
    let files: Vec<(String, String)> = ["a", "b", "c", "d", "e"]
        .iter()
        .map(|name| (format!("{name}.md"), note(&format!("# {name}"))))
        .chain([
            ("index.md".to_string(), "# PG\n".to_string()),
            ("log.md".to_string(), "# Log\n".to_string()),
        ])
        .collect();
    let borrowed: Vec<(&str, &str)> = files
        .iter()
        .map(|(path, text)| (path.as_str(), text.as_str()))
        .collect();
    app_with(&[("pg", &borrowed)], Config::default()).await
}

/// A new connection of the key `key_id` (stored by [`writer`] before). A
/// context pins the published snapshot it first reads for the rest of its
/// life, so a test that reads again after another writer published takes a
/// new one, as the next tool call would.
fn fresh(test: &TestApp, key_id: &str) -> ToolContext {
    context(
        test,
        principal_as(key_id, Access::Write, &[], Some("pg")),
        None,
    )
}

/// Publishes `body` as `path`'s body in a changeset of its own.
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
    publish_handle(ctx, &handle).await.unwrap();
}

/// Publishes `handle`.
async fn publish_handle(
    ctx: &ToolContext,
    handle: &str,
) -> Result<crate::mcp::changesets::Published, OkfError> {
    publish(
        ctx,
        PublishParams {
            message: "test".to_string(),
            changeset: handle.to_string(),
            override_lint: false,
        },
    )
    .await
}

/// The published revision of `path` in `pg`.
async fn published_revision(test: &TestApp, path: &str) -> Option<i32> {
    let state = test.app.catalog("pg").await.unwrap().unwrap();
    state.current().revision(path)
}

async fn entry_for(test: &TestApp, handle: &str, path: &str) -> Option<EntryRow> {
    let row = changeset_row(test, handle).await;
    changesets::entries(test.app.main_db().await.executor(), row.id)
        .await
        .unwrap()
        .into_iter()
        .find(|entry| entry.path == path)
}

/// The `revision` `get_concept` reports for `path`.
async fn revision(test: &TestApp, handle: Option<&str>, path: &str) -> Option<i32> {
    get_concept(&fresh(test, "writer-a"), concept_params(path, handle))
        .await
        .unwrap()
        .revision
}

/// The `revision` `read_document` reports for the root index.
async fn document_revision(test: &TestApp, handle: Option<&str>) -> Option<i32> {
    read_document(
        &fresh(test, "writer-a"),
        ReadDocumentParams {
            at: None,
            revision: None,
            path: Some("/index.md".to_string()),
            catalog: None,
            changeset: handle.map(str::to_string),
        },
    )
    .await
    .unwrap()
    .revision
}

/// Creates a minimal note at `path` in `handle`.
async fn create_note(ctx: &ToolContext, path: &str, handle: &str) -> Result<WriteReport, OkfError> {
    create_concept(
        ctx,
        CreateConceptParams {
            path: path.to_string(),
            frontmatter: serde_json::from_value(serde_json::json!({"type": "Note"})).unwrap(),
            body: "# n\n".to_string(),
            index_summary: None,
            index_section: None,
            folder_summary: None,
            by: None,
            changeset: handle.to_string(),
        },
    )
    .await
}

fn concept_params(path: &str, changeset: Option<&str>) -> GetConceptParams {
    GetConceptParams {
        at: None,
        revision: None,
        path: path.to_string(),
        catalog: None,
        links: false,
        raw: false,
        section: None,
        full: false,
        changeset: changeset.map(str::to_string),
    }
}

fn conflict_files(error: OkfError) -> Vec<ConflictFile> {
    match error {
        OkfError::Conflict { files } => files,
        other => panic!("expected a Conflict, got {other:?}"),
    }
}

/// One write tool applied to its own file, with an optional expected revision.
type Call = for<'a> fn(
    &'a ToolContext,
    String,
    Option<i32>,
) -> std::pin::Pin<
    Box<dyn std::future::Future<Output = Result<WriteReport, OkfError>> + Send + 'a>,
>;

fn edit_call<'a>(
    ctx: &'a ToolContext,
    handle: String,
    expected: Option<i32>,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<WriteReport, OkfError>> + Send + 'a>>
{
    Box::pin(edit_document(
        ctx,
        EditDocumentParams {
            path: "/a.md".to_string(),
            old_str: "# a".to_string(),
            new_str: "# a edited".to_string(),
            replace_all: false,
            expected_revision: expected,
            changeset: handle,
        },
    ))
}

fn replace_call<'a>(
    ctx: &'a ToolContext,
    handle: String,
    expected: Option<i32>,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<WriteReport, OkfError>> + Send + 'a>>
{
    Box::pin(replace_body(
        ctx,
        ReplaceBodyParams {
            path: "/b".to_string(),
            body: "# b replaced\n".to_string(),
            expected_revision: expected,
            changeset: handle,
        },
    ))
}

fn frontmatter_call<'a>(
    ctx: &'a ToolContext,
    handle: String,
    expected: Option<i32>,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<WriteReport, OkfError>> + Send + 'a>>
{
    Box::pin(set_frontmatter(
        ctx,
        SetFrontmatterParams {
            path: "/c".to_string(),
            key: "title".to_string(),
            value: serde_json::json!("Renamed"),
            expected_revision: expected,
            changeset: handle,
        },
    ))
}

fn delete_call<'a>(
    ctx: &'a ToolContext,
    handle: String,
    expected: Option<i32>,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<WriteReport, OkfError>> + Send + 'a>>
{
    Box::pin(delete_concept(
        ctx,
        DeleteConceptParams {
            path: "/d".to_string(),
            expected_revision: expected,
            changeset: handle,
        },
    ))
}

fn move_call<'a>(
    ctx: &'a ToolContext,
    handle: String,
    expected: Option<i32>,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<WriteReport, OkfError>> + Send + 'a>>
{
    Box::pin(move_concept(
        ctx,
        MoveConceptParams {
            old: "/e".to_string(),
            new: "/e2".to_string(),
            folder_summary: None,
            expected_revision: expected,
            changeset: handle,
        },
    ))
}

/// Every tool with `expected_revision`: a matching one writes, a stale one is
/// refused with a Conflict naming the expected and the published revision and
/// stores nothing, and none behaves as before.
#[tokio::test(flavor = "multi_thread")]
async fn each_write_tool_checks_the_expected_revision_at_write_time() {
    let test = pg().await;
    let ours = writer(&test, "writer-a", "pg").await;
    let theirs = writer(&test, "writer-b", "pg").await;
    let cases: [(&str, &str, Call); 5] = [
        ("a.md", "edit_document", edit_call),
        ("b.md", "replace_body", replace_call),
        ("c.md", "set_frontmatter", frontmatter_call),
        ("d.md", "delete_concept", delete_call),
        ("e.md", "move_concept", move_call),
    ];
    for (path, tool, call) in cases {
        let seen = published_revision(&test, path).await;
        assert_eq!(seen, Some(1), "{tool}");
        // Someone else publishes between the caller's read and its write.
        publish_body(&theirs, path, &format!("# {path} by another\n")).await;
        let now = published_revision(&test, path).await;
        assert_eq!(now, Some(2), "{tool}");

        let stale = open(&ours).await;
        let error = call(&ours, stale.clone(), seen).await.unwrap_err();
        assert_eq!(
            conflict_files(error),
            [ConflictFile {
                path: format!("/{path}"),
                base_revision: seen,
                current_revision: now,
            }],
            "{tool}"
        );
        assert!(entry_for(&test, &stale, path).await.is_none(), "{tool}");

        let fresh = open(&ours).await;
        call(&ours, fresh.clone(), now).await.unwrap();
        let entry = entry_for(&test, &fresh, path).await.unwrap();
        assert_eq!(entry.base_revision, now, "{tool}");

        // Absent: no check, as before.
        let plain = open(&ours).await;
        call(&ours, plain.clone(), None).await.unwrap();
        assert!(entry_for(&test, &plain, path).await.is_some(), "{tool}");
    }
}

/// A matching expected revision that differs from the base of the changeset's
/// own entry is refused, and the entry keeps its base and text.
#[tokio::test(flavor = "multi_thread")]
async fn an_expected_revision_must_also_match_the_existing_entrys_base() {
    let test = pg().await;
    let ours = writer(&test, "writer-a", "pg").await;
    let theirs = writer(&test, "writer-b", "pg").await;
    let handle = open(&ours).await;
    edit_call(&ours, handle.clone(), Some(1)).await.unwrap();
    let before = entry_for(&test, &handle, "a.md").await.unwrap();
    assert_eq!(before.base_revision, Some(1));
    publish_body(&theirs, "a.md", "# a by another\n").await;
    assert_eq!(published_revision(&test, "a.md").await, Some(2));

    // 2 is the published revision, but the entry was built on 1.
    let again = |expected| {
        edit_document(
            &ours,
            EditDocumentParams {
                path: "/a.md".to_string(),
                old_str: "# a edited".to_string(),
                new_str: "# a twice".to_string(),
                replace_all: false,
                expected_revision: expected,
                changeset: handle.clone(),
            },
        )
    };
    let error = again(Some(2)).await.unwrap_err();
    assert_eq!(
        conflict_files(error),
        [ConflictFile {
            path: "/a.md".to_string(),
            base_revision: Some(2),
            current_revision: Some(2),
        }]
    );
    assert_eq!(entry_for(&test, &handle, "a.md").await.unwrap(), before);
    // Naming the entry's own base is refused too, as the published moved on.
    let error = again(Some(1)).await.unwrap_err();
    assert_eq!(conflict_files(error)[0].current_revision, Some(2));
    assert_eq!(entry_for(&test, &handle, "a.md").await.unwrap(), before);
    // Without the parameter the write is as it always was.
    again(None).await.unwrap();
    let after = entry_for(&test, &handle, "a.md").await.unwrap();
    assert_eq!(after.base_revision, Some(1));
}

/// `get_concept` and `read_document` report the revision the shown content
/// was built on, outside and through a changeset.
#[tokio::test(flavor = "multi_thread")]
async fn reads_report_the_revision_the_content_was_built_on() {
    let test = pg().await;
    let ours = writer(&test, "writer-a", "pg").await;
    let theirs = writer(&test, "writer-b", "pg").await;
    assert_eq!(revision(&test, None, "/a").await, Some(1));

    let handle = open(&ours).await;
    // No entry: the published revision.
    assert_eq!(revision(&test, Some(&handle), "/a").await, Some(1));
    // A fresh entry: its base.
    edit_call(&ours, handle.clone(), None).await.unwrap();
    assert_eq!(revision(&test, Some(&handle), "/a").await, Some(1));
    // Published moves on: outside the changeset 2, through it the stale entry's base.
    publish_body(&theirs, "a.md", "# a by another\n").await;
    assert_eq!(revision(&test, None, "/a").await, Some(2));
    assert_eq!(revision(&test, Some(&handle), "/a").await, Some(1));
    // A path only the changeset creates has none.
    create_note(&ours, "/fresh.md", &handle).await.unwrap();
    assert_eq!(revision(&test, Some(&handle), "/fresh").await, None);

    // read_document: the same rule on an index.
    let index = published_revision(&test, "index.md").await;
    assert!(index.is_some());
    assert_eq!(document_revision(&test, None).await, index);
    edit_index(&ours, &handle, "# PG edited", index)
        .await
        .unwrap();
    assert_eq!(document_revision(&test, Some(&handle)).await, index);
    let other = open(&theirs).await;
    edit_index(&theirs, &other, "# PG by another", index)
        .await
        .unwrap();
    publish_handle(&theirs, &other).await.unwrap();
    let now = published_revision(&test, "index.md").await;
    assert_eq!(now, index.map(|revision| revision + 1));
    assert_eq!(document_revision(&test, None).await, now);
    // The stale entry reports the revision it was built on.
    assert_eq!(document_revision(&test, Some(&handle)).await, index);
}

/// Replaces the root index's heading with `text`, expecting `expected`.
async fn edit_index(
    ctx: &ToolContext,
    handle: &str,
    text: &str,
    expected: Option<i32>,
) -> Result<WriteReport, OkfError> {
    edit_document(
        ctx,
        EditDocumentParams {
            path: "/index.md".to_string(),
            old_str: "# PG".to_string(),
            new_str: text.to_string(),
            replace_all: false,
            expected_revision: expected,
            changeset: handle.to_string(),
        },
    )
    .await
}

/// `create_concept` is the create-if-absent form: it refuses an existing
/// path, and two changesets creating the same new path conflict at publish.
#[tokio::test(flavor = "multi_thread")]
async fn create_concept_is_create_if_absent() {
    let test = pg().await;
    let ours = writer(&test, "writer-a", "pg").await;
    let theirs = writer(&test, "writer-b", "pg").await;
    let first = open(&ours).await;
    let error = create_note(&ours, "/a.md", &first).await.unwrap_err();
    assert!(matches!(error, OkfError::AlreadyExists { .. }), "{error:?}");

    let (mine, other) = (open(&ours).await, open(&theirs).await);
    create_note(&ours, "/new.md", &mine).await.unwrap();
    create_note(&theirs, "/new.md", &other).await.unwrap();
    publish_handle(&theirs, &other).await.unwrap();
    let error = publish_handle(&ours, &mine).await.unwrap_err();
    assert!(matches!(error, OkfError::Conflict { .. }), "{error:?}");
}

/// One generated step of the two-client schedule.
#[derive(Debug, Clone, Copy)]
enum Step {
    /// The client reads the concept through its changeset.
    Read,
    /// The client reads the published concept, outside any changeset.
    ReadPublished,
    /// The client writes a body computed from what it last read, with the
    /// revision it read as `expected_revision`.
    Write,
    /// The client publishes its changeset.
    Publish,
}

/// What a client holds between steps.
#[derive(Debug, Default)]
struct Client {
    /// The changeset it writes to; opened lazily, replaced after a publish or a refusal.
    handle: Option<String>,
    /// The `(revision, body)` it last read.
    seen: Option<(i32, String)>,
    /// The base of its changeset's entry for the concept, once it has written.
    entry_base: Option<i32>,
    /// What it wrote: the body, and the revision it expected.
    written: Option<(String, i32)>,
}

/// The app the property test's cases share, with its own runtime: a
/// database per case would take seconds each. Every case uses a concept of
/// its own, so cases do not see each other.
struct Shared {
    runtime: tokio::runtime::Runtime,
    test: TestApp,
}

static SHARED: std::sync::OnceLock<Shared> = std::sync::OnceLock::new();
static NEXT_CASE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// The shared app, started on first use with the keys `writer-a` and `writer-b`.
fn shared() -> &'static Shared {
    SHARED.get_or_init(|| {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("a runtime");
        let test = runtime.block_on(async {
            let test = pg().await;
            for key in ["writer-a", "writer-b"] {
                crate::mcp::testing::store_key(&test, key).await;
            }
            test
        });
        Shared { runtime, test }
    })
}

/// Runs `schedule` (`(client, step)` pairs) on a new concept and checks the
/// no-lost-update invariant. Panics on a violation.
async fn run_schedule(test: &TestApp, case: usize, schedule: &[(usize, Step)]) {
    let path = format!("case{case}.md");
    let name = format!("/case{case}");
    let keys = ["writer-a", "writer-b"];
    // The concept starts at revision 1, published by a third key.
    let setup = fresh(test, "writer-a");
    let handle = open(&setup).await;
    create_note(&setup, &path, &handle).await.unwrap();
    publish_handle(&setup, &handle).await.unwrap();
    let initial = get_concept(&fresh(test, "writer-a"), concept_params(&name, None))
        .await
        .unwrap();
    assert_eq!(initial.revision, Some(1));
    let mut clients = [Client::default(), Client::default()];
    // The published body at each revision, as observed after each publish.
    let mut history = std::collections::BTreeMap::from([(
        1,
        initial.body.expect("a small body").trim_end().to_string(),
    )]);
    for (turn, &(who, step)) in schedule.iter().enumerate() {
        let ctx = fresh(test, keys[who]);
        let ctx = &ctx;
        let published = published_revision(test, &path).await.unwrap();
        if clients[who].handle.is_none() {
            clients[who] = Client {
                handle: Some(open(ctx).await),
                ..Client::default()
            };
        }
        let client = &mut clients[who];
        let handle = client.handle.clone().unwrap();
        match step {
            Step::Read => {
                let found = get_concept(ctx, concept_params(&name, Some(&handle)))
                    .await
                    .unwrap();
                let revision = found.revision.expect("a published concept has a revision");
                let body = found.body.expect("a small body").trim_end().to_string();
                // Own pending text reads back as the entry's base; anything
                // else is the published text at that revision.
                match &client.written {
                    Some((text, _)) => {
                        assert_eq!(Some(revision), client.entry_base, "turn {turn}");
                        assert_eq!(&body, text, "turn {turn}");
                    }
                    None => {
                        assert_eq!(revision, published, "turn {turn}");
                        assert_eq!(Some(&body), history.get(&revision), "turn {turn}");
                    }
                }
                client.seen = Some((revision, body));
            }
            Step::ReadPublished => {
                let found = get_concept(ctx, concept_params(&name, None)).await.unwrap();
                let revision = found.revision.expect("a published concept has a revision");
                let body = found.body.expect("a small body").trim_end().to_string();
                assert_eq!(revision, published, "turn {turn}");
                assert_eq!(Some(&body), history.get(&revision), "turn {turn}");
                client.seen = Some((revision, body));
            }
            Step::Write => {
                let Some((seen_revision, seen_body)) = client.seen.clone() else {
                    continue;
                };
                let body = format!("{seen_body} +w{who}t{turn}");
                let result = replace_body(
                    ctx,
                    ReplaceBodyParams {
                        path: name.clone(),
                        body: format!("{body}\n"),
                        expected_revision: Some(seen_revision),
                        changeset: handle.clone(),
                    },
                )
                .await;
                // The rule: the revision read is still published and, with an
                // entry already, is that entry's base.
                let allowed = seen_revision == published
                    && client.entry_base.is_none_or(|base| base == seen_revision);
                match (allowed, result) {
                    (true, Ok(_)) => {
                        client.entry_base.get_or_insert(seen_revision);
                        client.written = Some((body, seen_revision));
                    }
                    (false, Err(error)) => {
                        let files = conflict_files(error);
                        assert_eq!(files.len(), 1, "turn {turn}");
                        assert_eq!(files[0].base_revision, Some(seen_revision));
                        assert_eq!(files[0].current_revision, Some(published));
                        // The client discards the changeset and starts over.
                        *client = Client::default();
                    }
                    (allowed, other) => {
                        panic!("turn {turn}: allowed={allowed} but the write gave {other:?}")
                    }
                }
            }
            Step::Publish => {
                let Some((body, expected)) = client.written.clone() else {
                    continue;
                };
                let result = publish_handle(ctx, &handle).await;
                *client = Client::default();
                if expected == published {
                    result.unwrap_or_else(|error| {
                        panic!("turn {turn}: a write on the published revision failed: {error:?}")
                    });
                    let now = published_revision(test, &path).await.unwrap();
                    assert_eq!(now, published + 1, "turn {turn}");
                    // No lost update: the new text extends the text of the
                    // revision it was computed from, which was the latest.
                    let base = history.get(&expected).expect("a known revision");
                    assert!(body.starts_with(base.as_str()), "turn {turn}");
                    history.insert(now, body);
                } else {
                    // Built on an older revision: publish must refuse it.
                    let error = result.expect_err("a stale write must not publish");
                    assert!(
                        matches!(error, OkfError::Conflict { .. }),
                        "turn {turn}: {error:?}"
                    );
                    assert_eq!(
                        published_revision(test, &path).await,
                        Some(published),
                        "turn {turn}"
                    );
                }
            }
        }
    }
}

/// Draws a schedule of up to 8 moves over two clients. A move is a whole
/// read-then-write (from the changeset or from the published text), a
/// publish, or a lone read or write, so the interleavings that matter (a
/// publish between another client's read and write) come up often.
fn draw_schedule(tc: &hegel::TestCase) -> Vec<(usize, Step)> {
    use hegel::generators::integers;
    let count = tc.draw_silent(integers::<usize>().max_value(8));
    let mut schedule = Vec::new();
    for _ in 0..count {
        let who = tc.draw_silent(integers::<usize>().max_value(1));
        match tc.draw_silent(integers::<u8>().max_value(6)) {
            0 | 1 => schedule.extend([(who, Step::Read), (who, Step::Write)]),
            2 | 3 => schedule.extend([(who, Step::ReadPublished), (who, Step::Write)]),
            4 | 5 => schedule.push((who, Step::Publish)),
            _ => schedule.push((who, Step::Write)),
        }
    }
    schedule
}

/// Two clients doing read, compute, write with `expected_revision`, publish,
/// in generated orders: no update is lost. Every write is accepted exactly
/// when the revision it names is still the published one (and the entry's
/// base), every successful publish extends the text of the revision it was
/// computed from, and a stale write is refused at write time or at publish.
/// The cases share one database.
#[hegel::test(
    test_cases = 100,
    derandomize = true,
    suppress_health_check = [hegel::HealthCheck::TooSlow]
)]
fn two_clients_never_lose_an_update(tc: hegel::TestCase) {
    let schedule = draw_schedule(&tc);
    tc.note(&format!("{schedule:#?}"));
    let shared = shared();
    let case = NEXT_CASE.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    shared
        .runtime
        .block_on(run_schedule(&shared.test, case, &schedule));
}

/// A stale caller gets the Conflict even when the op would fail first on
/// text that has moved on (review of #1680): an `old_str` the intervening
/// publish removed, a source deleted or moved since the read, a path
/// deleted since the read.
#[tokio::test(flavor = "multi_thread")]
async fn a_stale_expected_revision_wins_over_the_ops_own_error() {
    let test = pg().await;
    let ours = writer(&test, "writer-a", "pg").await;
    let theirs = writer(&test, "writer-b", "pg").await;

    // edit_document: the published body no longer holds `old_str`.
    publish_body(&theirs, "a.md", "# other text\n").await;
    let handle = open(&ours).await;
    let error = edit_call(&ours, handle.clone(), Some(1)).await.unwrap_err();
    assert_eq!(
        conflict_files(error),
        [ConflictFile {
            path: "/a.md".to_string(),
            base_revision: Some(1),
            current_revision: Some(2),
        }]
    );
    // Without the parameter the op's own error is unchanged.
    let error = edit_call(&ours, handle.clone(), None).await.unwrap_err();
    assert!(matches!(error, OkfError::EditMismatch { .. }), "{error:?}");
    assert!(entry_for(&test, &handle, "a.md").await.is_none());

    // delete_concept and move_concept: the path was deleted since the read.
    for (path, call) in [("d.md", delete_call as Call), ("e.md", move_call as Call)] {
        let gone = open(&theirs).await;
        delete_concept(
            &theirs,
            DeleteConceptParams {
                path: format!("/{path}"),
                expected_revision: None,
                changeset: gone.clone(),
            },
        )
        .await
        .unwrap();
        publish_handle(&theirs, &gone).await.unwrap();
        let handle = open(&ours).await;
        let error = call(&ours, handle.clone(), Some(1)).await.unwrap_err();
        // The latest revision is the deletion's, as for `revert`.
        assert_eq!(
            conflict_files(error),
            [ConflictFile {
                path: format!("/{path}"),
                base_revision: Some(1),
                current_revision: Some(2),
            }],
            "{path}"
        );
        assert!(entry_for(&test, &handle, path).await.is_none(), "{path}");
        // Without the parameter the op reports the missing concept.
        let error = call(&ours, handle, None).await.unwrap_err();
        assert!(matches!(error, OkfError::NotFound { .. }), "{error:?}");
    }

    // move_concept: the source was moved away since the read.
    let moved = open(&theirs).await;
    move_concept(
        &theirs,
        MoveConceptParams {
            old: "/b".to_string(),
            new: "/b2".to_string(),
            folder_summary: None,
            expected_revision: None,
            changeset: moved.clone(),
        },
    )
    .await
    .unwrap();
    publish_handle(&theirs, &moved).await.unwrap();
    let handle = open(&ours).await;
    let error = move_concept(
        &ours,
        MoveConceptParams {
            old: "/b".to_string(),
            new: "/b3".to_string(),
            folder_summary: None,
            expected_revision: Some(1),
            changeset: handle.clone(),
        },
    )
    .await
    .unwrap_err();
    assert_eq!(
        conflict_files(error),
        [ConflictFile {
            path: "/b.md".to_string(),
            base_revision: Some(1),
            current_revision: Some(2),
        }]
    );
}
