//! `search` with `attachments: true` (plan Task 12, issue #1380): attachment
//! text is found only through a live manifest the caller can read.

use bytes::Bytes;
use sqlx::PgPool;
use uuid::Uuid;

use crate::attachments::ingest::{self, Source};
use crate::attachments::manifest::{AttachmentName, AttachmentPath, Digest, Manifest};
use crate::attachments::testing::{fixture, Fixture};
use crate::error::OkfError;
use crate::mcp::search::{run, SearchParams, SearchResult};
use crate::mcp::testing::{context, open, principal};
use crate::store::keys::Access;

// The fixtures are shared with the integration tests; one copy is compiled
// into the library's tests, in `write_attachment_tests`.
use crate::write_attachment_tests::fixtures;

const WORDS: &str = "The quarterly ledger reconciliation notes mention zebrafish genomes.\n";

fn live(seed: u8) -> Manifest {
    Manifest::Live {
        incarnation: Uuid::from_u128(u128::from(seed)),
        media_type: "text/plain".to_string(),
        sha256: Digest::from_bytes([seed; 32]),
        size: 3,
        uploaded_by: "alice".to_string(),
    }
}

fn purged(seed: u8) -> Manifest {
    Manifest::Purged {
        media_type: "text/plain".to_string(),
        purged: true,
        sha256: Digest::from_bytes([seed; 32]),
        size: 3,
    }
}

fn params(query: &str, attachments: bool) -> SearchParams {
    SearchParams {
        query: query.to_string(),
        catalogs: Some(vec!["pg".to_string()]),
        concept_type: None,
        tags: Vec::new(),
        status: None,
        limit: None,
        changeset: None,
        attachments: Some(attachments),
    }
}

/// Publishes `text` as the attachment at `path` (a manifest through the
/// fixture, plus the text ingest would have captured).
async fn publish_text(pool: &PgPool, catalog_id: i64, path: &str, seed: u8, text: &str) {
    fixtures::seed_manifest(pool, catalog_id, path, &live(seed)).await;
    add_text(pool, catalog_id, seed, text).await;
}

async fn add_text(pool: &PgPool, catalog_id: i64, seed: u8, text: &str) {
    sqlx::query("INSERT INTO attachment_text (catalog_id, sha256, text) VALUES ($1, $2, $3)")
        .bind(catalog_id)
        .bind([seed; 32].as_slice())
        .bind(text)
        .execute(pool)
        .await
        .expect("insert the text");
}

fn paths(result: &SearchResult) -> Vec<&str> {
    result
        .attachments
        .iter()
        .map(|hit| hit.path.as_str())
        .collect()
}

/// Stages `bytes` as `a.files/<name>` through the real ingest.
async fn stage(fx: &Fixture, handle: &str, name: &str, bytes: &[u8]) {
    let pinned = fx
        .ctx
        .changeset(handle, Access::Write)
        .await
        .expect("pin the changeset");
    let path = AttachmentPath::new("a.md", AttachmentName::new(name).unwrap()).unwrap();
    ingest::stage(
        &fx.ctx,
        &pinned,
        &path,
        Source::Bytes(Bytes::copy_from_slice(bytes)),
        None,
        None,
    )
    .await
    .expect("stage the attachment");
}

#[tokio::test(flavor = "multi_thread")]
async fn attachment_text_is_searchable() {
    let fx = fixture(|_| {}).await;
    let (pool, id) = (fx.pool(), fx.catalog_id().await);
    publish_text(&pool, id, "a.files/notes.txt", 1, WORDS).await;

    let found = run(&fx.ctx, params("zebrafish", true)).await.unwrap();

    assert_eq!(paths(&found), ["/a.files/notes.txt"]);
    let hit = &found.attachments[0];
    assert_eq!(
        (hit.catalog.as_str(), hit.concept.as_str()),
        ("pg", "/a.md")
    );
    assert!(!hit.catalog_label.is_empty());
    assert!(hit.snippet.contains("zebrafish"), "{}", hit.snippet);
    // The flag is off by default and a term that is absent finds nothing.
    assert!(run(&fx.ctx, params("zebrafish", false))
        .await
        .unwrap()
        .attachments
        .is_empty());
    assert!(run(&fx.ctx, params("giraffe", true))
        .await
        .unwrap()
        .attachments
        .is_empty());
    // The field is left out of the JSON when empty, so the output is unchanged.
    let json = serde_json::to_value(run(&fx.ctx, params("giraffe", true)).await.unwrap()).unwrap();
    assert!(json.get("attachments").is_none(), "{json}");
}

#[tokio::test(flavor = "multi_thread")]
async fn results_are_ranked_then_by_path_and_capped_by_limit() {
    let fx = fixture(|_| {}).await;
    let (pool, id) = (fx.pool(), fx.catalog_id().await);
    publish_text(&pool, id, "a.files/b.txt", 1, "ledger ledger ledger ledger").await;
    publish_text(
        &pool,
        id,
        "a.files/c.txt",
        2,
        "ledger and many other words here",
    )
    .await;
    publish_text(
        &pool,
        id,
        "a.files/a.txt",
        3,
        "ledger and many other words here",
    )
    .await;

    let all = run(&fx.ctx, params("ledger", true)).await.unwrap();
    let mut one = params("ledger", true);
    one.limit = Some(1);
    let capped = run(&fx.ctx, one).await.unwrap();

    assert_eq!(
        paths(&all),
        ["/a.files/b.txt", "/a.files/a.txt", "/a.files/c.txt"]
    );
    assert_eq!(paths(&capped), ["/a.files/b.txt"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn deleted_and_purged_attachments_are_not_found() {
    let fx = fixture(|_| {}).await;
    let (pool, id) = (fx.pool(), fx.catalog_id().await);
    publish_text(&pool, id, "a.files/kept.txt", 1, WORDS).await;
    publish_text(&pool, id, "a.files/deleted.txt", 2, WORDS).await;
    publish_text(&pool, id, "a.files/tombstone.txt", 3, WORDS).await;
    publish_text(&pool, id, "a.files/dropped.txt", 4, WORDS).await;
    publish_text(&pool, id, "a.files/reuploaded.txt", 5, WORDS).await;
    // A delete: the document row stays, marked deleted.
    sqlx::query(
        "UPDATE documents SET deleted_at = now() WHERE catalog_id = $1 AND path = 'a.files/deleted.txt'",
    )
    .bind(id)
    .execute(&pool)
    .await
    .unwrap();
    // A purge leaves a tombstone and no blob row (its text goes with it); here
    // the tombstone alone, then the blob drop alone, each hide the text.
    fixtures::seed_manifest(&pool, id, "a.files/tombstone.txt", &purged(3)).await;
    fixtures::seed_manifest(&pool, id, "a.files/dropped.txt", &purged(4)).await;
    fixtures::drop_blob(&pool, id, &Digest::from_bytes([4; 32])).await;
    // The blob was purged and uploaded again: a new incarnation, while this
    // manifest still names the old one.
    sqlx::query(
        "UPDATE attachment_blobs SET incarnation = $3 WHERE catalog_id = $1 AND sha256 = $2",
    )
    .bind(id)
    .bind([5u8; 32].as_slice())
    .bind(Uuid::from_u128(99))
    .execute(&pool)
    .await
    .unwrap();

    let found = run(&fx.ctx, params("zebrafish", true)).await.unwrap();

    assert_eq!(paths(&found), ["/a.files/kept.txt"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn staged_attachments_are_found_with_their_changeset() {
    let fx = fixture(|_| {}).await;
    let (pool, id) = (fx.pool(), fx.catalog_id().await);
    // Staging first: the first attachment makes the catalog ready, which a
    // fixture-seeded manifest does not.
    stage(&fx, &fx.handle, "new.txt", WORDS.as_bytes()).await;
    // A second changeset of the same key, with its own staged upload.
    let other = open(&fx.ctx).await;
    stage(&fx, &other, "other.txt", WORDS.as_bytes()).await;
    publish_text(&pool, id, "a.files/old.txt", 1, WORDS).await;
    let through = |handle: &str| {
        let mut with = params("zebrafish", true);
        with.changeset = Some(handle.to_string());
        with
    };

    let published = run(&fx.ctx, params("zebrafish", true)).await.unwrap();
    let staged = run(&fx.ctx, through(&fx.handle)).await.unwrap();
    let elsewhere = run(&fx.ctx, through(&other)).await.unwrap();
    // The changeset deletes the published one (an entry without content).
    sqlx::query(
        "INSERT INTO changeset_entries (changeset_id, path, content, attachment_manifest) \
         SELECT id, 'a.files/old.txt', NULL, true FROM changesets WHERE handle = $1",
    )
    .bind(&fx.handle)
    .execute(&pool)
    .await
    .unwrap();
    let deleted = run(&fx.ctx, through(&fx.handle)).await.unwrap();

    // Without a changeset the staged uploads, which are not published, are never found.
    assert_eq!(paths(&published), ["/a.files/old.txt"]);
    assert_eq!(paths(&staged), ["/a.files/new.txt", "/a.files/old.txt"]);
    assert_eq!(
        paths(&elsewhere),
        ["/a.files/old.txt", "/a.files/other.txt"]
    );
    assert_eq!(paths(&deleted), ["/a.files/new.txt"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn attachment_hits_are_separate_from_concept_hits() {
    let fx = fixture(|_| {}).await;
    let (pool, id) = (fx.pool(), fx.catalog_id().await);
    publish_text(
        &pool,
        id,
        "a.files/notes.txt",
        1,
        "A note about the document.",
    )
    .await;

    let found = run(&fx.ctx, params("note", true)).await.unwrap();

    // `a.md` holds "A note." and answers in `hits`; the attachment in `attachments`.
    assert_eq!(
        found
            .hits
            .iter()
            .map(|hit| hit.hit.hit.path.as_str())
            .collect::<Vec<_>>(),
        ["/a.md"]
    );
    assert_eq!(paths(&found), ["/a.files/notes.txt"]);
    // Without the flag the concept hits are the same and nothing else is added.
    let plain = run(&fx.ctx, params("note", false)).await.unwrap();
    assert_eq!(plain.hits, found.hits);
    assert!(plain.attachments.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn another_catalogs_text_and_unreachable_catalogs_are_never_returned() {
    let fx = fixture(|_| {}).await;
    let (pool, id) = (fx.pool(), fx.catalog_id().await);
    publish_text(&pool, id, "a.files/mine.txt", 1, WORDS).await;
    // A second catalog holds the same bytes, and a third lives on a lost store.
    let store = fx
        .test
        .catalog_on_new_store("store-b", "other", &[("o.md", "---\ntype: Note\n---\nx\n")])
        .await;
    let other_db = fx.test.app.store_db(&store).await.unwrap();
    let other_id: i64 = sqlx::query_scalar("SELECT id FROM catalog_state")
        .fetch_one(other_db.pool())
        .await
        .unwrap();
    publish_text(other_db.pool(), other_id, "o.files/theirs.txt", 1, WORDS).await;
    let lost = fx
        .test
        .catalog_on_new_store("store-c", "lost", &[("l.md", "---\ntype: Note\n---\nx\n")])
        .await;
    let reaching = |names: &[&str]| {
        let mut with = params("zebrafish", true);
        with.catalogs = Some(names.iter().map(ToString::to_string).collect());
        with
    };

    // The key reaches `pg` only: its search never carries `other`'s text, and
    // naming `other` is refused as for concepts.
    let mine = run(&fx.ctx, reaching(&["pg"])).await.unwrap();
    let refused = run(&fx.ctx, reaching(&["pg", "other"])).await;
    // A key that reaches both sees each catalog's own attachment.
    let all = context(&fx.test, principal(&[], None), None);
    let both = run(&all, reaching(&["pg", "other"])).await.unwrap();
    fx.test.make_unreachable(&lost).await;
    let with_lost = run(&all, reaching(&["pg", "other", "lost"])).await.unwrap();

    assert_eq!(paths(&mine), ["/a.files/mine.txt"]);
    assert!(
        matches!(refused, Err(OkfError::CatalogNotSelected { .. })),
        "{refused:?}"
    );
    let by_catalog: Vec<(&str, &str)> = both
        .attachments
        .iter()
        .map(|hit| (hit.catalog.as_str(), hit.path.as_str()))
        .collect();
    assert_eq!(
        by_catalog,
        [
            ("pg", "/a.files/mine.txt"),
            ("other", "/o.files/theirs.txt")
        ]
    );
    // An unreachable store is named and the others still answer.
    assert_eq!(with_lost.unavailable, ["lost"]);
    assert_eq!(with_lost.attachments, both.attachments);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_query_reads_the_text_through_its_gin_index() {
    let fx = fixture(|_| {}).await;
    let (pool, id) = (fx.pool(), fx.catalog_id().await);
    publish_text(&pool, id, "a.files/notes.txt", 1, WORDS).await;
    let db = fx.test.app.main_db().await;
    // A catalog with many text rows and one rare term: the shape the index is
    // for. (Over a handful of rows the primary key's range is cheaper.)
    sqlx::query(
        "INSERT INTO attachment_blobs (catalog_id, sha256, size, created_at, published_at, incarnation) \
         SELECT $1, decode(md5(n::text) || md5(n::text || 'x'), 'hex'), 1, now(), now(), gen_random_uuid() \
         FROM generate_series(1, 3000) AS n",
    )
    .bind(id)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO attachment_text (catalog_id, sha256, text) \
         SELECT catalog_id, sha256, 'common words about nothing in particular' \
         FROM attachment_blobs WHERE catalog_id = $1 AND sha256 <> $2",
    )
    .bind(id)
    .bind([1u8; 32].as_slice())
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("ANALYZE attachment_text")
        .execute(&pool)
        .await
        .unwrap();
    let mut conn = db.pool().acquire().await.unwrap();
    // The 3000 rows are still few: forbid the plans the planner could take
    // for a table this small, to see that it can use the index.
    sqlx::query("SET enable_seqscan = off")
        .execute(&mut *conn)
        .await
        .unwrap();
    let plan: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "EXPLAIN {}",
        crate::store::attachment_search::SEARCH_SQL
    )))
    .bind(id)
    .bind("zebrafish")
    .bind(None::<i64>)
    .bind(20_i64)
    .bind("MaxWords=5")
    .fetch_all(&mut *conn)
    .await
    .unwrap();

    let plan = plan.join("\n");
    assert!(plan.contains("attachment_text_tsv"), "{plan}");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_query_is_read_as_web_search_syntax() {
    let fx = fixture(|_| {}).await;
    let (pool, id) = (fx.pool(), fx.catalog_id().await);
    publish_text(
        &pool,
        id,
        "a.files/ledger.txt",
        1,
        "the ledger was balanced",
    )
    .await;
    publish_text(
        &pool,
        id,
        "a.files/both.txt",
        2,
        "the ledger of a zebrafish colony",
    )
    .await;
    publish_text(&pool, id, "a.files/fish.txt", 3, "zebrafish colony only").await;
    let found = |query: &'static str| {
        let ctx = &fx.ctx;
        async move {
            let result = run(ctx, params(query, true)).await.unwrap();
            let mut names: Vec<String> = result
                .attachments
                .iter()
                .map(|hit| hit.path.trim_start_matches("/a.files/").to_string())
                .collect();
            names.sort();
            names
        }
    };

    // Every word is required by default.
    assert_eq!(found("ledger zebrafish").await, ["both.txt"]);
    // `or` makes either enough.
    assert_eq!(
        found("balanced or zebrafish").await,
        ["both.txt", "fish.txt", "ledger.txt"]
    );
    assert_eq!(
        found("ledger or zebrafish").await,
        ["both.txt", "fish.txt", "ledger.txt"]
    );
    // `-word` excludes.
    assert_eq!(found("ledger -zebrafish").await, ["ledger.txt"]);
    // A quoted phrase needs the words together, in order.
    assert_eq!(found("\"ledger of a\"").await, ["both.txt"]);
    assert!(found("\"zebrafish ledger\"").await.is_empty());
    // Whole words, not substrings or stems.
    assert!(found("ledg").await.is_empty());
    assert!(found("zebrafishes").await.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_catalog_the_caller_cannot_read_yields_no_attachment_hits() {
    let fx = fixture(|_| {}).await;
    let (pool, id) = (fx.pool(), fx.catalog_id().await);
    publish_text(&pool, id, "a.files/notes.txt", 1, WORDS).await;
    let readable = run(&fx.ctx, params("zebrafish", true)).await.unwrap();

    // A key that does not reach `pg` is refused as for concepts, and the
    // default selection of a key reaching another catalog never includes it.
    let stranger = context(&fx.test, principal(&["elsewhere"], Some("elsewhere")), None);
    let named = run(&stranger, params("zebrafish", true)).await;
    // A closed catalog (its team suspended) is refused for the key that
    // reaches it, with no attachment hits in the answer.
    crate::mcp::testing::suspend_catalogs(&fx.test, &["pg"]).await;
    let suspended = run(&fx.ctx, params("zebrafish", true)).await;

    assert_eq!(paths(&readable), ["/a.files/notes.txt"]);
    assert!(
        matches!(named, Err(OkfError::CatalogNotSelected { .. })),
        "{named:?}"
    );
    assert!(
        matches!(suspended, Err(OkfError::Suspended { .. })),
        "{suspended:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_api_search_route_takes_the_attachments_flag() {
    use crate::http::api::testing::send;

    let fx = fixture(|_| {}).await;
    let (pool, id) = (fx.pool(), fx.catalog_id().await);
    publish_text(&pool, id, "a.files/notes.txt", 1, WORDS).await;
    let secret = crate::mcp::testing::stored_secret_of(
        &fx.test,
        crate::db::TEST_USER,
        "reader",
        Access::Read,
        &["pg"],
        false,
    )
    .await;

    let (status, with) = send(
        &fx.test,
        "GET",
        "/api/v1/search?q=zebrafish&catalogs=pg&attachments=true",
        Some(&secret),
        None,
    )
    .await;
    let (_, without) = send(
        &fx.test,
        "GET",
        "/api/v1/search?q=zebrafish&catalogs=pg",
        Some(&secret),
        None,
    )
    .await;

    assert_eq!(status, axum::http::StatusCode::OK);
    assert_eq!(with["attachments"][0]["path"], "/a.files/notes.txt");
    assert_eq!(with["attachments"][0]["concept"], "/a.md");
    assert_eq!(with["attachments"][0]["catalog"], "pg");
    assert!(without.get("attachments").is_none(), "{without}");
}

#[tokio::test(flavor = "multi_thread")]
async fn attachment_search_never_reaches_a_catalog_the_key_does_not() {
    let fx = fixture(|_| {}).await;
    let (pool, id) = (fx.pool(), fx.catalog_id().await);
    publish_text(&pool, id, "a.files/mine.txt", 1, WORDS).await;
    // `other` holds matching text but the fixture's key reaches `pg` only.
    let store = fx
        .test
        .catalog_on_new_store("store-b", "other", &[("o.md", "---\ntype: Note\n---\nx\n")])
        .await;
    let other_db = fx.test.app.store_db(&store).await.unwrap();
    let other_id: i64 = sqlx::query_scalar("SELECT id FROM catalog_state")
        .fetch_one(other_db.pool())
        .await
        .unwrap();
    publish_text(other_db.pool(), other_id, "o.files/theirs.txt", 1, WORDS).await;

    // No catalog named: the default selection is the key's reach.
    let unnamed = run(&fx.ctx, params("zebrafish", true)).await.unwrap();
    // Naming it is refused, with no attachment hits in the answer.
    let named_other = {
        let mut with = params("zebrafish", true);
        with.catalogs = Some(vec!["other".to_string()]);
        run(&fx.ctx, with).await
    };

    assert_eq!(paths(&unnamed), ["/a.files/mine.txt"]);
    assert!(unnamed.attachments.iter().all(|hit| hit.catalog == "pg"));
    assert!(
        matches!(named_other, Err(OkfError::CatalogNotSelected { .. })),
        "{named_other:?}"
    );
}
