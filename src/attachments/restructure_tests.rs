//! Restructuring carries attachments (plan Task 11, issue #1379): `move_concept`,
//! `delete_concept` and `split_concept` with real ingested attachments, and
//! `move_attachment`, all through the tools (so through `write::apply`), then
//! published and read back. The pure ops' own tests are in `okf::ops`; the path
//! carry itself is tested in `write_attachment_tests.rs` (Task 7).

use std::time::Duration;

use crate::attachments::sweep;
use crate::attachments::testing::{fixture_with, Fixture};
use crate::error::OkfError;
use crate::mcp::attachments::{
    attach_inline, get_attachment, move_attachment, AttachInlineParams, AttachmentDownload,
    GetAttachmentParams, MoveAttachmentParams,
};
use crate::mcp::changesets::{
    discard, publish, revert, DiscardParams, PublishParams, RevertParams,
};
use crate::mcp::restructure::{
    delete_concept, move_concept, split_concept, DeleteConceptParams, MoveConceptParams,
    SplitConceptParams,
};
use crate::mcp::testing::open;

const ROOT_INDEX: &str = "# PG\n\n# Sections\n\n* [Infra](/infra/index.md) - systems\n";
const INFRA_INDEX: &str = "# Infra\n\n* [Ntp](ntp.md) - the clock\n";
/// A concept that links its own attachment relatively, as authors do.
const NTP: &str = "---\ntype: System\ntitle: Ntp\ndescription: The clock.\n---\n\
                   # Ntp\n\nJump to [Ports](#ports). See the [diagram](ntp.files/pic.txt).\n\n## Ports\n\nUDP 123, \
                   see [the picture](ntp.files/pic.txt).\n";
/// The body line of a document that links the attachment two ways.
const HUB_LINKS: &str = "Absolute [pic](/infra/ntp.files/pic.txt) and relative \
                         [pic](infra/ntp.files/pic.txt).\n";
const HUB: &str = "---\ntype: Note\ntitle: Hub\ndescription: Links.\n---\n\
                   Absolute [pic](/infra/ntp.files/pic.txt) and relative \
                   [pic](infra/ntp.files/pic.txt).\n";
/// A second concept with the same shape, with its own files.
const TWO: &str = "---\ntype: System\ntitle: Two\ndescription: Another.\n---\n# Two\n";
const LOG: &str =
    "# Log\n\n## 2026-12-01\n\n* **Update:** Attached [pic](/infra/ntp.files/pic.txt).\n";
/// The attachment's text.
const PIC: &str = "diagram text\n";

const WAIT: Duration = Duration::from_secs(5);

/// A catalog with `infra/ntp.md` holding one published attachment, `pic.txt`.
async fn seeded(extra: &[(&str, &str)]) -> Fixture {
    let mut files = vec![
        ("index.md", ROOT_INDEX),
        ("infra/index.md", INFRA_INDEX),
        ("infra/ntp.md", NTP),
        ("hub.md", HUB),
        ("log.md", LOG),
    ];
    files.extend_from_slice(extra);
    let fx = fixture_with(&files, |_| {}).await;
    attach(&fx, &fx.handle, "infra/ntp.md", "pic.txt", PIC).await;
    publish_handle(&fx, &fx.handle)
        .await
        .expect("publish the attachment");
    fx
}

/// Stages `text` as `name` of `concept` in `handle`.
async fn attach(fx: &Fixture, handle: &str, concept: &str, name: &str, text: &str) {
    // Boxed: ingest's future is large, and a test holds several of them on a
    // small thread stack.
    Box::pin(attach_inline(
        &fx.ctx,
        AttachInlineParams {
            changeset: handle.to_string(),
            concept: concept.to_string(),
            filename: name.to_string(),
            text: Some(text.to_string()),
            base64: None,
            media_type: None,
        },
    ))
    .await
    .expect("stage the attachment");
}

/// Publishes `handle`.
async fn publish_handle(
    fx: &Fixture,
    handle: &str,
) -> Result<crate::mcp::changesets::Published, OkfError> {
    publish(
        &fx.ctx,
        PublishParams {
            message: "restructure".to_string(),
            changeset: handle.to_string(),
            override_lint: false,
        },
    )
    .await
}

fn move_to(handle: &str, old: &str, new: &str) -> MoveConceptParams {
    MoveConceptParams {
        old: old.to_string(),
        new: new.to_string(),
        folder_summary: None,
        expected_revision: None,
        changeset: handle.to_string(),
    }
}

fn move_file(
    handle: &str,
    from: &str,
    to_concept: &str,
    filename: Option<&str>,
) -> MoveAttachmentParams {
    MoveAttachmentParams {
        changeset: handle.to_string(),
        from: from.to_string(),
        to_concept: to_concept.to_string(),
        filename: filename.map(str::to_string),
    }
}

fn delete_params(handle: &str, path: &str) -> DeleteConceptParams {
    DeleteConceptParams {
        path: path.to_string(),
        expected_revision: None,
        changeset: handle.to_string(),
    }
}

/// `get_attachment` for `path` with its text.
async fn read_inline(fx: &Fixture, path: &str) -> Result<AttachmentDownload, OkfError> {
    get_attachment(
        &fx.ctx,
        GetAttachmentParams {
            path: path.to_string(),
            catalog: None,
            revision: None,
            changeset: None,
            inline: true,
        },
    )
    .await
}

/// The changeset's entries as `(path, content as text, is a deletion)`.
async fn staged(fx: &Fixture, handle: &str) -> Vec<(String, String, bool)> {
    let rows: Vec<(String, Option<Vec<u8>>)> = sqlx::query_as(
        "SELECT e.path, e.content FROM changeset_entries e \
         JOIN changesets c ON c.id = e.changeset_id WHERE c.handle = $1 ORDER BY e.path",
    )
    .bind(handle)
    .fetch_all(&fx.pool())
    .await
    .expect("read the entries");
    rows.into_iter()
        .map(|(path, content)| {
            let deleted = content.is_none();
            let text = String::from_utf8_lossy(&content.unwrap_or_default()).into_owned();
            (path, text, deleted)
        })
        .collect()
}

/// The staged text of `path`, if the changeset writes it.
async fn staged_text(fx: &Fixture, handle: &str, path: &str) -> Option<String> {
    staged(fx, handle)
        .await
        .into_iter()
        .find(|(entry, _, deleted)| entry == path && !deleted)
        .map(|(_, text, _)| text)
}

/// The published text of `path`.
async fn published_text(fx: &Fixture, path: &str) -> Option<String> {
    sqlx::query_scalar(
        "SELECT convert_from(content, 'UTF8') FROM documents \
         WHERE catalog_id = $1 AND path = $2 AND deleted_at IS NULL",
    )
    .bind(fx.catalog_id().await)
    .bind(path)
    .fetch_optional(&fx.pool())
    .await
    .expect("read the document")
}

#[tokio::test(flavor = "multi_thread")]
async fn moving_a_concept_relinks_links_to_its_attachments() {
    let fx = seeded(&[]).await;
    let blobs = fx.count("attachment_blobs").await;
    let objects = fx.objects();
    let handle = open(&fx.ctx).await;

    move_concept(&fx.ctx, move_to(&handle, "infra/ntp", "playbooks/ntp"))
        .await
        .expect("move the concept");

    // The manifest moved untouched, and the old path is a deletion.
    let entries = staged(&fx, &handle).await;
    let deleted = |path: &str| {
        entries
            .iter()
            .any(|(entry, _, gone)| entry == path && *gone)
    };
    assert!(deleted("infra/ntp.files/pic.txt"), "{entries:?}");
    assert!(
        staged_text(&fx, &handle, "playbooks/ntp.files/pic.txt")
            .await
            .is_some_and(|manifest| manifest.contains("sha256")),
        "{entries:?}"
    );
    // Links into the file follow it: in the moved concept (written relative to
    // its old place), in another document (both styles) and in the log.
    let moved = staged_text(&fx, &handle, "playbooks/ntp.md").await.unwrap();
    assert!(moved.contains("(/playbooks/ntp.files/pic.txt)"), "{moved}");
    assert!(!moved.contains("infra/ntp.files"), "{moved}");
    // A fragment-only link to the document itself still names it, not the old path.
    assert!(moved.contains("[Ports](#ports)"), "{moved}");
    let hub = staged_text(&fx, &handle, "hub.md").await.unwrap();
    // Each link keeps its style: absolute stays absolute, relative stays relative.
    assert!(hub.contains("(/playbooks/ntp.files/pic.txt)"), "{hub}");
    assert!(hub.contains("(playbooks/ntp.files/pic.txt)"), "{hub}");
    assert!(!hub.contains("infra/ntp.files"), "{hub}");
    let log = staged_text(&fx, &handle, "log.md").await.unwrap();
    assert!(log.contains("(/playbooks/ntp.files/pic.txt)"), "{log}");

    // Publish passes its link check, and the file reads back from its new path.
    publish_handle(&fx, &handle)
        .await
        .expect("publish the move");
    let read = read_inline(&fx, "/playbooks/ntp.files/pic.txt")
        .await
        .unwrap();
    assert_eq!(read.text.as_deref(), Some(PIC));
    let gone = read_inline(&fx, "/infra/ntp.files/pic.txt")
        .await
        .unwrap_err();
    assert_eq!(gone.kind(), "NotFound", "{gone}");
    // The move made no copy: one blob row, one object.
    assert_eq!(fx.count("attachment_blobs").await, blobs);
    assert_eq!(fx.objects(), objects);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_move_replays_its_attachment_relinks_onto_a_log_entry_published_meanwhile() {
    let fx = seeded(&[]).await;
    let mover = open(&fx.ctx).await;
    move_concept(&fx.ctx, move_to(&mover, "infra/ntp", "playbooks/ntp"))
        .await
        .unwrap();
    // Someone else appends to the log and publishes first.
    let other = open(&fx.ctx).await;
    crate::mcp::writes::log(
        &fx.ctx,
        crate::mcp::writes::LogParams {
            text: "Another entry, see [pic](/infra/ntp.files/pic.txt).".to_string(),
            kind: None,
            changeset: other.clone(),
        },
    )
    .await
    .expect("log");
    publish_handle(&fx, &other)
        .await
        .expect("publish the log entry");

    // The move's log edit is a replay, so it lands on the newer text.
    publish_handle(&fx, &mover).await.expect("publish the move");

    let log = published_text(&fx, "log.md").await.unwrap();
    assert!(!log.contains("infra/ntp.files"), "{log}");
    assert_eq!(
        log.matches("(/playbooks/ntp.files/pic.txt)").count(),
        2,
        "{log}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn deleting_a_concept_deletes_its_ingested_attachments() {
    let fx = seeded(&[]).await;
    let handle = open(&fx.ctx).await;
    attach(&fx, &handle, "infra/ntp.md", "second.txt", "second\n").await;
    publish_handle(&fx, &handle).await.unwrap();
    let blobs = fx.count("attachment_blobs").await;
    let objects = fx.objects();
    assert_eq!((blobs, objects), (2, 2));
    // `hub.md` links the files too: take its links out first, so only the
    // concept's own links and the log's remain.
    let fix = open(&fx.ctx).await;
    crate::mcp::writes::edit_document(
        &fx.ctx,
        crate::mcp::writes::EditDocumentParams {
            path: "/hub.md".to_string(),
            old_str: HUB_LINKS.to_string(),
            new_str: "Nothing to see here.\n".to_string(),
            replace_all: false,
            expected_revision: None,
            changeset: fix.clone(),
        },
    )
    .await
    .expect("retarget the hub");
    publish_handle(&fx, &fix).await.unwrap();

    let handle = open(&fx.ctx).await;
    delete_concept(&fx.ctx, delete_params(&handle, "infra/ntp"))
        .await
        .expect("delete the concept and its attachments");

    let entries = staged(&fx, &handle).await;
    for path in [
        "infra/ntp.md",
        "infra/ntp.files/pic.txt",
        "infra/ntp.files/second.txt",
    ] {
        assert!(
            entries
                .iter()
                .any(|(entry, _, gone)| entry == path && *gone),
            "{path}: {entries:?}"
        );
    }
    // The log's link became plain text, as the concept's would.
    let log = staged_text(&fx, &handle, "log.md").await.unwrap();
    assert!(!log.contains("ntp.files"), "{log}");
    assert!(log.contains("Attached pic."), "{log}");
    publish_handle(&fx, &handle)
        .await
        .expect("publish the delete");
    let gone = read_inline(&fx, "/infra/ntp.files/pic.txt")
        .await
        .unwrap_err();
    assert_eq!(gone.kind(), "NotFound", "{gone}");

    // The bytes are kept for history: the deleted manifest's earlier revision
    // still reads, and no blob row or object was removed.
    let before = get_attachment(
        &fx.ctx,
        GetAttachmentParams {
            path: "/infra/ntp.files/pic.txt".to_string(),
            catalog: None,
            revision: Some(1),
            changeset: None,
            inline: true,
        },
    )
    .await
    .expect("the manifest's first revision still reads");
    assert_eq!(before.text.as_deref(), Some(PIC));
    assert_eq!(fx.count("attachment_blobs").await, blobs);
    assert_eq!(fx.objects(), objects);
}

#[tokio::test(flavor = "multi_thread")]
async fn delete_warns_about_links_to_its_attachments() {
    let fx = seeded(&[]).await;
    let handle = open(&fx.ctx).await;

    let error = delete_concept(&fx.ctx, delete_params(&handle, "infra/ntp"))
        .await
        .unwrap_err();

    // `hub.md` links the file twice (line 6, both on one line); the concept's
    // own links to its files and the log's do not count.
    let OkfError::StillLinked { path, links } = error else {
        panic!("expected StillLinked, got {error}");
    };
    assert_eq!(path, "/infra/ntp.md");
    assert_eq!(links.len(), 2, "{links:?}");
    assert!(
        links.iter().all(|link| link.source == "/hub.md"),
        "{links:?}"
    );
    assert!(staged(&fx, &handle).await.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_staged_attachment_deleted_with_its_concept_is_swept_not_orphaned() {
    let fx = seeded(&[("infra/two.md", TWO)]).await;
    let handle = open(&fx.ctx).await;
    attach(&fx, &handle, "infra/two.md", "new.txt", "never published\n").await;
    assert_eq!(fx.count("attachment_blobs").await, 2);

    // In the same changeset: the concept goes, and with it the only manifest
    // that names the unpublished blob.
    delete_concept(&fx.ctx, delete_params(&handle, "infra/two"))
        .await
        .expect("delete the concept and its staged file");
    age_everything(&fx).await;
    let db = fx.test.app.main_db().await;
    sweep::sweep_store(&fx.test.app, &db, WAIT).await.unwrap();

    // The published blob stays; the unreferenced unpublished one is gone.
    assert_eq!(fx.count("attachment_blobs").await, 1);
    assert_eq!(fx.objects(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn move_attachment_relinks() {
    let fx = seeded(&[("a.md", crate::attachments::testing::NOTE)]).await;
    let blobs = fx.count("attachment_blobs").await;
    let handle = open(&fx.ctx).await;

    let report = move_attachment(
        &fx.ctx,
        move_file(
            &handle,
            "/infra/ntp.files/pic.txt",
            "/a.md",
            Some("renamed.txt"),
        ),
    )
    .await
    .expect("move the attachment");

    assert!(
        report.touched.contains(&"/a.files/renamed.txt".to_string()),
        "{report:?}"
    );
    let entries = staged(&fx, &handle).await;
    assert!(
        entries
            .iter()
            .any(|(path, _, gone)| path == "infra/ntp.files/pic.txt" && *gone),
        "{entries:?}"
    );
    // The concept that owned it, the hub and the log all follow the file.
    // (The concept's own link was relative, so it stays relative.)
    for (path, link) in [
        ("infra/ntp.md", "(../a.files/renamed.txt)"),
        ("hub.md", "(/a.files/renamed.txt)"),
        ("hub.md", "(a.files/renamed.txt)"),
        ("log.md", "(/a.files/renamed.txt)"),
    ] {
        let text = staged_text(&fx, &handle, path).await.unwrap();
        assert!(text.contains(link), "{path}: {text}");
        assert!(!text.contains("ntp.files"), "{path}: {text}");
    }
    publish_handle(&fx, &handle)
        .await
        .expect("publish the move");
    let read = read_inline(&fx, "/a.files/renamed.txt").await.unwrap();
    assert_eq!(read.text.as_deref(), Some(PIC));
    assert_eq!(
        read_inline(&fx, "/infra/ntp.files/pic.txt")
            .await
            .unwrap_err()
            .kind(),
        "NotFound"
    );
    assert_eq!(fx.count("attachment_blobs").await, blobs);
}

#[tokio::test(flavor = "multi_thread")]
async fn move_attachment_refuses_in_a_catalog_that_is_not_ready() {
    // Ordinary content under a `.files` folder keeps the catalog from becoming ready.
    let fx = fixture_with(
        &[("infra/ntp.md", NTP), ("a.files/legacy.txt", "ordinary")],
        |_| {},
    )
    .await;

    let error = move_attachment(
        &fx.ctx,
        move_file(&fx.handle, "/infra/ntp.files/pic.txt", "/a.md", None),
    )
    .await
    .unwrap_err();

    assert_eq!(error.kind(), "Refused", "{error}");
    assert!(error.to_string().contains("a.files/legacy.txt"), "{error}");
    assert!(staged(&fx, &fx.handle).await.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn move_attachment_refuses_bad_targets_and_writes_nothing() {
    let fx = seeded(&[("a.md", crate::attachments::testing::NOTE)]).await;
    let handle = open(&fx.ctx).await;
    // `a.md` already has a file of the name `pic.txt`.
    attach(&fx, &handle, "a.md", "pic.txt", "other\n").await;
    let before = staged(&fx, &handle).await;

    let cases = [
        // onto an existing attachment
        ("/infra/ntp.files/pic.txt", "/a.md", None, "Refused"),
        // onto itself
        ("/infra/ntp.files/pic.txt", "/infra/ntp.md", None, "Refused"),
        // into another attachment's folder (a file cannot own files)
        (
            "/infra/ntp.files/pic.txt",
            "/a.files/pic.txt",
            Some("x.txt"),
            "InvalidPath",
        ),
        // a concept that does not exist
        ("/infra/ntp.files/pic.txt", "/missing.md", None, "NotFound"),
        // an attachment that does not exist
        (
            "/infra/ntp.files/none.txt",
            "/a.md",
            Some("x.txt"),
            "NotFound",
        ),
        // not an attachment path
        ("/infra/ntp.md", "/a.md", Some("x.txt"), "InvalidPath"),
        // a name that is not one segment
        (
            "/infra/ntp.files/pic.txt",
            "/a.md",
            Some("sub/x.txt"),
            "InvalidPath",
        ),
    ];
    for (from, to, name, kind) in cases {
        let error = move_attachment(&fx.ctx, move_file(&handle, from, to, name))
            .await
            .unwrap_err();
        assert_eq!(error.kind(), kind, "{from} -> {to}: {error}");
    }
    assert_eq!(staged(&fx, &handle).await, before);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_staged_attachment_moved_in_its_changeset_stays_reachable() {
    let fx = seeded(&[("a.md", crate::attachments::testing::NOTE)]).await;
    let handle = open(&fx.ctx).await;
    attach(&fx, &handle, "a.md", "fresh.txt", "fresh bytes\n").await;
    move_attachment(
        &fx.ctx,
        move_file(&handle, "/a.files/fresh.txt", "/infra/ntp.md", None),
    )
    .await
    .expect("move the staged attachment");

    // The blob is unpublished until publish; the sweep keeps it because the
    // moved manifest names it.
    age_everything(&fx).await;
    let db = fx.test.app.main_db().await;
    sweep::sweep_store(&fx.test.app, &db, WAIT).await.unwrap();
    assert_eq!(fx.count("attachment_blobs").await, 2);

    publish_handle(&fx, &handle).await.expect("publish");
    let read = read_inline(&fx, "/infra/ntp.files/fresh.txt")
        .await
        .unwrap();
    assert_eq!(read.text.as_deref(), Some("fresh bytes\n"));
    assert_eq!(
        read_inline(&fx, "/a.files/fresh.txt")
            .await
            .unwrap_err()
            .kind(),
        "NotFound"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn split_concept_leaves_attachments_with_the_original() {
    let fx = seeded(&[]).await;
    let handle = open(&fx.ctx).await;

    split_concept(
        &fx.ctx,
        SplitConceptParams {
            path: "infra/ntp".to_string(),
            section: "Ports".to_string(),
            to: "playbooks/ports".to_string(),
            kind: None,
            title: None,
            description: Some("Ports.".to_string()),
            stub: None,
            sources: None,
            folder_summary: None,
            by: None,
            changeset: handle.clone(),
        },
    )
    .await
    .expect("split");

    // No attachment path is written, and the section's link to the file still
    // reaches it from its new concept.
    let entries = staged(&fx, &handle).await;
    assert!(
        entries.iter().all(|(path, _, _)| !path.contains(".files/")),
        "{entries:?}"
    );
    let ports = staged_text(&fx, &handle, "playbooks/ports.md")
        .await
        .unwrap();
    assert!(ports.contains("(/infra/ntp.files/pic.txt)"), "{ports}");
    publish_handle(&fx, &handle)
        .await
        .expect("publish the split");
    let read = read_inline(&fx, "/infra/ntp.files/pic.txt").await.unwrap();
    assert_eq!(read.text.as_deref(), Some(PIC));
}

#[tokio::test(flavor = "multi_thread")]
async fn revert_of_a_move_restores_attachment_paths() {
    let fx = seeded(&[]).await;
    let handle = open(&fx.ctx).await;
    move_concept(&fx.ctx, move_to(&handle, "infra/ntp", "playbooks/ntp"))
        .await
        .unwrap();
    publish_handle(&fx, &handle).await.unwrap();
    assert!(read_inline(&fx, "/infra/ntp.files/pic.txt").await.is_err());

    // Revert the old concept and its attachment to their last revisions before
    // the move (revision 1 of each, the move being revision 2 of both).
    let undo = open(&fx.ctx).await;
    for (path, revision) in [("/infra/ntp.md", 1), ("/infra/ntp.files/pic.txt", 1)] {
        revert(
            &fx.ctx,
            RevertParams {
                path: path.to_string(),
                revision,
                expected_revision: None,
                changeset: undo.clone(),
            },
        )
        .await
        .unwrap_or_else(|error| panic!("{path}: {error}"));
    }
    publish_handle(&fx, &undo)
        .await
        .expect("publish the revert");

    let read = read_inline(&fx, "/infra/ntp.files/pic.txt").await.unwrap();
    assert_eq!(read.text.as_deref(), Some(PIC));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_discarded_move_leaves_the_attachment_where_it_was() {
    let fx = seeded(&[]).await;
    let handle = open(&fx.ctx).await;
    move_concept(&fx.ctx, move_to(&handle, "infra/ntp", "playbooks/ntp"))
        .await
        .unwrap();

    discard(
        &fx.ctx,
        DiscardParams {
            paths: None,
            changeset: handle,
        },
    )
    .await
    .unwrap();

    let read = read_inline(&fx, "/infra/ntp.files/pic.txt").await.unwrap();
    assert_eq!(read.text.as_deref(), Some(PIC));
}

/// Makes every upload intent and blob row look two days old.
async fn age_everything(fx: &Fixture) {
    for sql in [
        "UPDATE attachment_uploads SET created_at = now() - interval '2 days'",
        "UPDATE attachment_blobs SET created_at = now() - interval '2 days'",
    ] {
        sqlx::query(sql).execute(&fx.pool()).await.unwrap();
    }
}
