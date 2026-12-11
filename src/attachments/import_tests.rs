//! Import with real bytes (plan Task 13, issue #1381): attachments in an
//! archive become blobs and manifests, tombstones become purged manifests,
//! and every refusal leaves the catalog as it was.

use std::sync::Arc;

use sqlx::PgPool;

use crate::archive::{read_tarball_spooled, write_tarball, ExportFile, SpooledArchive};
use crate::attachments::import::{import_archive, AttachmentImport};
use crate::attachments::ingest::ensure_ready;
use crate::attachments::manifest::{Digest, Manifest};
use crate::attachments::publish_tests::{publish_it, stage};
use crate::attachments::readiness::{try_mark_ready, Readiness};
use crate::attachments::sweep;
use crate::attachments::testing::{fixture, high_vocabulary_text, Fixture};
use crate::error::OkfError;
use crate::store::audit::AuditActor;
use crate::store::catalogs;
use crate::store::export::{export_spooled, export_with, ExportOptions};
use crate::store::import::{import_with, ImportOptions, ImportReport, ImportScope};

const NOTE: &str = "---\ntype: Note\ntitle: A\ndescription: A note.\n---\n# A\n";
const SECOND: &str = "---\ntype: Note\ntitle: B\ndescription: Another note.\n---\n# B\n";

/// A `.tar.gz` of `entries`.
fn gz(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let modified = chrono::Utc::now();
    let files: Vec<ExportFile<'_>> = entries
        .iter()
        .map(|&(path, content)| ExportFile {
            path,
            content: content.into(),
            executable: false,
            modified,
        })
        .collect();
    write_tarball(Vec::new(), files).expect("an in-memory tarball")
}

/// A tombstone's JSON, as an export writes it.
fn tombstone(media_type: &str, seed: u8, size: u64) -> Vec<u8> {
    Manifest::Purged {
        media_type: media_type.to_string(),
        purged: true,
        sha256: Digest::from_bytes([seed; 32]),
        size,
    }
    .to_bytes()
    .expect("a manifest serializes")
}

/// The SHA-256 of `bytes`.
fn digest_of(bytes: &[u8]) -> Digest {
    use sha2::{Digest as _, Sha256};
    Digest::from_bytes(Sha256::digest(bytes).into())
}

/// Reads `bytes` the way the routes do: attachments spooled.
fn spooled(bytes: &[u8]) -> SpooledArchive {
    let dir = tempfile::tempdir().expect("a spool directory");
    read_tarball_spooled(bytes, 1 << 30, dir.path()).expect("a readable archive")
}

/// Imports `bytes` into `pg` with `--replace`.
async fn run(fx: &Fixture, bytes: &[u8]) -> Result<ImportReport, OkfError> {
    run_in(fx, "pg", bytes).await
}

/// Imports `bytes` into the catalog `name` with `--replace`.
async fn run_in(fx: &Fixture, name: &str, bytes: &[u8]) -> Result<ImportReport, OkfError> {
    let app = &fx.test.app;
    let row = app
        .catalog_row(name)
        .await
        .expect("the registry")
        .expect("the catalog");
    let db = app.catalog_db(&row).await.expect("the store");
    let audit = AuditActor::cli();
    let options = ImportOptions {
        replace: true,
        scope: ImportScope::Everything,
        expect_generation: None,
        expect_catalog_id: Some(row.id),
        actor: "test/import",
        audit: &audit,
        now: chrono::Utc::now(),
    };
    // Boxed: these futures are large and a test thread's stack is small.
    Box::pin(import_archive(app, &db, name, spooled(bytes), &options)).await
}

/// The stored content of a live document.
async fn content_of(fx: &Fixture, path: &str) -> Option<Vec<u8>> {
    sqlx::query_scalar("SELECT content FROM documents WHERE path = $1 AND deleted_at IS NULL")
        .bind(path)
        .fetch_optional(&fx.pool())
        .await
        .expect("read the document")
}

/// The catalog's generation.
async fn generation(fx: &Fixture) -> i64 {
    sqlx::query_scalar("SELECT generation FROM catalog_state")
        .fetch_one(&fx.pool())
        .await
        .expect("read the generation")
}

/// The paths of the live documents, in order.
async fn live_paths(pool: &PgPool) -> Vec<String> {
    sqlx::query_scalar("SELECT path FROM documents WHERE deleted_at IS NULL ORDER BY path")
        .fetch_all(pool)
        .await
        .expect("list the documents")
}

/// The problems of a refusal (panics on anything else).
fn problems(result: Result<ImportReport, OkfError>) -> Vec<String> {
    match result {
        Err(OkfError::ImportRefused { problems }) => problems,
        other => panic!("expected ImportRefused, got {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_attachment_in_an_archive_becomes_a_blob_and_a_manifest() {
    let fx = fixture(|_| {}).await;
    let archive = gz(&[
        ("a.md", NOTE.as_bytes()),
        ("AGENTS.md", b"# Agents\n"),
        ("a.files/notes.txt", b"hello attachments\n"),
    ]);

    let report = run(&fx, &archive).await.unwrap();

    assert_eq!(report.added, ["a.files/notes.txt"]);
    assert_eq!(fx.count("attachment_blobs").await, 1);
    assert_eq!(fx.objects(), 1);
    let manifest = Manifest::from_bytes(&content_of(&fx, "a.files/notes.txt").await.unwrap())
        .expect("a manifest");
    let Manifest::Live { sha256, size, .. } = manifest else {
        panic!("a live manifest");
    };
    assert_eq!(size, 18);
    assert_eq!(sha256, digest_of(b"hello attachments\n"));
    let flagged: Vec<(String, bool)> = sqlx::query_as(
        "SELECT path, attachment_manifest FROM revisions WHERE path LIKE 'a.files/%'",
    )
    .fetch_all(&fx.pool())
    .await
    .unwrap();
    assert_eq!(flagged, [("a.files/notes.txt".to_string(), true)]);
    let published: Vec<bool> =
        sqlx::query_scalar("SELECT published_at IS NOT NULL FROM attachment_blobs")
            .fetch_all(&fx.pool())
            .await
            .unwrap();
    assert_eq!(published, [true]);
    // The spooled copies and the intents are gone once the import committed.
    assert_eq!(fx.count("attachment_uploads").await, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn importing_the_same_bytes_twice_stores_one_blob() {
    let fx = fixture(|_| {}).await;
    let archive = gz(&[
        ("a.md", NOTE.as_bytes()),
        ("AGENTS.md", b"# Agents\n"),
        ("a.files/one.txt", b"same bytes\n"),
        ("a.files/two.txt", b"same bytes\n"),
    ]);

    run(&fx, &archive).await.unwrap();
    let again = run(&fx, &archive).await.unwrap();

    assert_eq!(fx.count("attachment_blobs").await, 1);
    assert_eq!(fx.objects(), 1);
    assert!(again.added.is_empty() && again.updated.is_empty());
    assert_eq!(again.unchanged, 4);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_tombstone_and_a_live_name_round_trip_without_colliding() {
    let fx = fixture(|_| {}).await;
    // `report.txt` is purged and `report.txt.purged.json` is not a name a live
    // attachment can have: the two never meet.
    let archive = gz(&[
        ("a.md", NOTE.as_bytes()),
        ("AGENTS.md", b"# Agents\n"),
        ("a.files/live.txt", b"still here\n"),
        (
            "a.files/report.txt.purged.json",
            &tombstone("text/plain", 7, 12),
        ),
    ]);
    run(&fx, &archive).await.unwrap();
    let purged = Manifest::from_bytes(&content_of(&fx, "a.files/report.txt").await.unwrap())
        .expect("a manifest");
    assert!(matches!(purged, Manifest::Purged { size: 12, .. }));
    assert!(content_of(&fx, "a.files/report.txt.purged.json")
        .await
        .is_none());

    // Export it again: the live bytes come back as the file, the purged
    // attachment as its tombstone.
    let db = {
        let row = fx.test.app.catalog_row("pg").await.unwrap().unwrap();
        fx.test.app.catalog_db(&row).await.unwrap()
    };
    let audit = AuditActor::cli();
    let (exported, _generation) = export_with(
        &db,
        "pg",
        Vec::new(),
        &ExportOptions {
            audit: &audit,
            now: chrono::Utc::now(),
            expect_catalog_id: None,
            blob_timeout: std::time::Duration::from_secs(300),
        },
        Some(fx.test.app.buckets()),
    )
    .await
    .unwrap();
    let back = spooled(&exported);
    assert_eq!(
        back.files.keys().cloned().collect::<Vec<_>>(),
        ["AGENTS.md", "a.files/report.txt.purged.json", "a.md"]
    );
    let live = back.attachments.keys().cloned().collect::<Vec<_>>();
    assert_eq!(live, ["a.files/live.txt"]);

    // And in again: nothing changes.
    let generation_before = generation(&fx).await;
    let again = run(&fx, &exported).await.unwrap();
    assert!(again.added.is_empty() && again.updated.is_empty() && again.deleted.is_empty());
    assert_eq!(generation(&fx).await, generation_before);
    assert_eq!(fx.count("attachment_blobs").await, 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_attachment_whose_concept_is_missing_is_refused_before_any_byte_is_stored() {
    let fx = fixture(|_| {}).await;
    let before = live_paths(&fx.pool()).await;
    let archive = gz(&[
        ("a.md", NOTE.as_bytes()),
        ("AGENTS.md", b"# Agents\n"),
        ("b.files/orphan.txt", b"no concept\n"),
        (
            "c.files/gone.txt.purged.json",
            &tombstone("text/plain", 1, 3),
        ),
    ]);

    let listed = problems(run(&fx, &archive).await);

    assert_eq!(listed.len(), 2, "{listed:?}");
    assert!(listed[0].starts_with("b.files/orphan.txt"));
    assert!(listed[1].starts_with("c.files/gone.txt"));
    assert_eq!(fx.count("attachment_blobs").await, 0);
    assert_eq!(fx.count("attachment_uploads").await, 0);
    assert_eq!(fx.objects(), 0);
    assert_eq!(live_paths(&fx.pool()).await, before);
}

#[tokio::test(flavor = "multi_thread")]
async fn invalid_attachment_names_and_tombstones_are_all_listed() {
    let fx = fixture(|_| {}).await;
    let live_manifest = Manifest::Live {
        incarnation: uuid::Uuid::from_u128(1),
        media_type: "text/plain".to_string(),
        sha256: Digest::from_bytes([1; 32]),
        size: 1,
        uploaded_by: "alice".to_string(),
    }
    .to_bytes()
    .unwrap();
    let archive = gz(&[
        ("a.md", NOTE.as_bytes()),
        ("AGENTS.md", b"# Agents\n"),
        // A name that is a concept's.
        ("a.files/sneaky.md", b"# not a concept\n"),
        // A tombstone that is not a purged manifest.
        ("a.files/live.txt.purged.json", &live_manifest),
        // A tombstone that is not JSON.
        ("a.files/junk.txt.purged.json", b"not json"),
        // Not under any concept at all.
        (".files/stray.txt", b"stray\n"),
    ]);

    let listed = problems(run(&fx, &archive).await);

    assert_eq!(listed.len(), 4, "{listed:?}");
    assert_eq!(fx.count("attachment_blobs").await, 0);
    assert_eq!(fx.objects(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_file_and_its_own_tombstone_are_refused_together() {
    let fx = fixture(|_| {}).await;
    let archive = gz(&[
        ("a.md", NOTE.as_bytes()),
        ("AGENTS.md", b"# Agents\n"),
        ("a.files/x.txt", b"bytes\n"),
        ("a.files/x.txt.purged.json", &tombstone("text/plain", 2, 6)),
    ]);

    let listed = problems(run(&fx, &archive).await);

    assert_eq!(listed.len(), 1, "{listed:?}");
    assert!(listed[0].contains("both as a file and as a purged tombstone"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_catalog_past_its_quota_refuses_the_import_and_keeps_nothing() {
    let fx = fixture(|_| {}).await;
    catalogs::set_attachment_quota(
        fx.test.app.accounts().executor(),
        "pg",
        Some(5),
        &AuditActor::cli(),
        chrono::Utc::now(),
    )
    .await
    .unwrap();
    let before = live_paths(&fx.pool()).await;
    let archive = gz(&[
        ("a.md", NOTE.as_bytes()),
        ("AGENTS.md", b"# Agents\n"),
        ("a.files/big.txt", b"more than five bytes\n"),
    ]);

    let error = run(&fx, &archive).await.unwrap_err();

    assert_eq!(error.kind(), "AttachmentQuotaExceeded");
    assert_eq!(fx.count("attachment_blobs").await, 0);
    assert_eq!(fx.count("attachment_uploads").await, 0);
    assert_eq!(fx.objects(), 0);
    assert_eq!(live_paths(&fx.pool()).await, before);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_oversize_attachment_is_refused_and_leaves_no_temporary_copy() {
    let fx = fixture(|config| config.attachments.max_file_size = bytesize::ByteSize::b(8)).await;
    let archive = gz(&[
        ("a.md", NOTE.as_bytes()),
        ("AGENTS.md", b"# Agents\n"),
        ("a.files/big.txt", b"far more than eight bytes\n"),
    ]);

    let error = run(&fx, &archive).await.unwrap_err();

    assert_eq!(error.kind(), "AttachmentTooLarge");
    assert_eq!(fx.count("attachment_uploads").await, 0);
    assert_eq!(fx.objects(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failure_inside_the_transaction_writes_no_document_and_keeps_the_intents() {
    let fx = fixture(|_| {}).await;
    let app = &fx.test.app;
    let row = app.catalog_row("pg").await.unwrap().unwrap();
    ensure_ready(app, &row).await.unwrap();
    let db = app.catalog_db(&row).await.unwrap();
    let audit = AuditActor::cli();
    let options = ImportOptions {
        replace: true,
        scope: ImportScope::Everything,
        expect_generation: None,
        expect_catalog_id: None,
        actor: "test/import",
        audit: &audit,
        now: chrono::Utc::now(),
    };
    let archive = gz(&[
        ("a.md", NOTE.as_bytes()),
        ("AGENTS.md", b"# Agents\n"),
        ("a.files/notes.txt", b"hello attachments\n"),
        ("b.md", SECOND.as_bytes()),
    ]);
    let before = (live_paths(&fx.pool()).await, generation(&fx).await);
    // The fault runs after the blobs are finalized, inside the transaction.
    let mut attach = crate::attachments::import::testing_prepare(app, &row, spooled(&archive))
        .await
        .expect("prepared");
    attach.0.fault = Some(Box::new(|| {
        Err(OkfError::Refused {
            reason: "injected".to_string(),
        })
    }));

    let result = import_with(&db, "pg", attach.1, &mut attach.0, &options).await;

    assert!(matches!(result, Err(OkfError::Refused { ref reason }) if reason == "injected"));
    // Nothing was written, and the blob rows rolled back with the transaction.
    assert_eq!(
        (live_paths(&fx.pool()).await, generation(&fx).await),
        before
    );
    assert_eq!(fx.count("attachment_blobs").await, 0);
    // The intents stay: they inventory what finalize promoted, for the sweep.
    assert_eq!(fx.count("attachment_uploads").await, 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_readiness_change_during_the_import_is_a_conflict_not_a_misread() {
    let fx = fixture(|_| {}).await;
    let app = &fx.test.app;
    let row = app.catalog_row("pg").await.unwrap().unwrap();
    let db = app.catalog_db(&row).await.unwrap();
    let audit = AuditActor::cli();
    let options = ImportOptions {
        replace: true,
        scope: ImportScope::Everything,
        expect_generation: None,
        expect_catalog_id: None,
        actor: "test/import",
        audit: &audit,
        now: chrono::Utc::now(),
    };
    let files = || {
        spooled(&gz(&[
            ("a.md", NOTE.as_bytes()),
            ("AGENTS.md", b"# Agents\n"),
            ("a.files/x.png", b"ordinary file\n"),
        ]))
        .into_files()
        .unwrap()
    };
    // Classified as not ready, then the first attachment call made it ready.
    ensure_ready(app, &row).await.unwrap();

    let stale = import_with(
        &db,
        "pg",
        files(),
        &mut AttachmentImport::plain(false),
        &options,
    )
    .await;
    // A caller that classified nothing may not write a `.files/` path of a
    // ready catalog either.
    let unchecked = import_with(
        &db,
        "pg",
        files(),
        &mut AttachmentImport::unchecked(),
        &options,
    )
    .await;

    assert!(matches!(stale, Err(OkfError::Refused { .. })), "{stale:?}");
    assert!(
        matches!(unchecked, Err(OkfError::Refused { .. })),
        "{unchecked:?}"
    );
    assert_eq!(content_of(&fx, "a.files/x.png").await, None);
}

#[tokio::test(flavor = "multi_thread")]
async fn without_attachments_enabled_an_archive_imports_as_it_always_did() {
    let fx = fixture(|config| config.attachments.enabled = false).await;
    let archive = gz(&[
        ("a.md", NOTE.as_bytes()),
        ("AGENTS.md", b"# Agents\n"),
        ("b.md", SECOND.as_bytes()),
    ]);

    let report = run(&fx, &archive).await.unwrap();

    assert_eq!(report.added, ["b.md"]);
    assert_eq!(fx.count("attachment_blobs").await, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_machinery_import_ignores_attachments() {
    let fx = fixture(|_| {}).await;
    let app = &fx.test.app;
    let row = app.catalog_row("pg").await.unwrap().unwrap();
    let db = app.catalog_db(&row).await.unwrap();
    let audit = AuditActor::cli();
    let options = ImportOptions {
        replace: true,
        scope: ImportScope::Machinery,
        expect_generation: None,
        expect_catalog_id: None,
        actor: "test/import",
        audit: &audit,
        now: chrono::Utc::now(),
    };
    // An attachment already lives in the catalog.
    run(
        &fx,
        &gz(&[
            ("a.md", NOTE.as_bytes()),
            ("AGENTS.md", b"# Agents\n"),
            ("a.files/x.txt", b"kept\n"),
        ]),
    )
    .await
    .unwrap();
    let manifest_before = content_of(&fx, "a.files/x.txt").await.unwrap();
    let revisions = |fx: &Fixture| {
        let pool = fx.pool();
        async move {
            sqlx::query_scalar::<_, i64>(
                "SELECT count(*) FROM revisions WHERE path = 'a.files/x.txt'",
            )
            .fetch_one(&pool)
            .await
            .unwrap()
        }
    };
    let revisions_before = revisions(&fx).await;
    let blobs_before = (fx.count("attachment_blobs").await, fx.objects());
    // The archive brings machinery, a new attachment, and a tombstone for the
    // live one's name: none of the last two may be read.
    let archive = gz(&[
        ("AGENTS.md", b"# New rules\n"),
        ("a.files/y.txt", b"ignored\n"),
        ("a.files/x.txt.purged.json", &tombstone("text/plain", 7, 5)),
    ]);

    let report = Box::pin(import_archive(app, &db, "pg", spooled(&archive), &options))
        .await
        .unwrap();

    assert_eq!(report.updated, ["AGENTS.md"]);
    assert_eq!(
        content_of(&fx, "a.files/x.txt").await.unwrap(),
        manifest_before
    );
    assert_eq!(content_of(&fx, "a.files/x.txt.purged.json").await, None);
    assert_eq!(content_of(&fx, "a.files/y.txt").await, None);
    assert_eq!(revisions(&fx).await, revisions_before);
    assert_eq!(
        (fx.count("attachment_blobs").await, fx.objects()),
        blobs_before
    );
}

/// What the command line does with a machinery-only archive that carries no
/// attachment: the plain import, which must not take the retained manifests
/// of a catalog that already holds attachments for incoming writes.
#[tokio::test(flavor = "multi_thread")]
async fn a_plain_machinery_import_keeps_the_attachments_of_a_ready_catalog() {
    let fx = fixture(|_| {}).await;
    let app = &fx.test.app;
    run(
        &fx,
        &gz(&[
            ("a.md", NOTE.as_bytes()),
            ("AGENTS.md", b"# Agents\n"),
            ("a.files/x.txt", b"kept\n"),
        ]),
    )
    .await
    .unwrap();
    let manifest_before = content_of(&fx, "a.files/x.txt").await.unwrap();
    let row = app.catalog_row("pg").await.unwrap().unwrap();
    let db = app.catalog_db(&row).await.unwrap();
    let audit = AuditActor::cli();
    let options = ImportOptions {
        replace: true,
        scope: ImportScope::Machinery,
        expect_generation: None,
        expect_catalog_id: None,
        actor: "test/import",
        audit: &audit,
        now: chrono::Utc::now(),
    };
    let files = read_tarball_spooled(
        gz(&[("AGENTS.md", b"# New rules\n")]).as_slice(),
        u64::MAX,
        fx.dir.path(),
    )
    .unwrap()
    .into_files()
    .unwrap();

    let report = crate::store::import::import(&db, "pg", files, &options)
        .await
        .unwrap();

    assert_eq!(report.updated, ["AGENTS.md"]);
    assert_eq!(
        content_of(&fx, "a.files/x.txt").await.unwrap(),
        manifest_before
    );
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

/// One sweep pass over the fixture's store.
async fn sweep_once(fx: &Fixture) -> sweep::StoreSweep {
    let db = fx.test.app.main_db().await;
    sweep::sweep_store(&fx.test.app, &db, std::time::Duration::from_secs(5))
        .await
        .unwrap()
}

/// Exports `pg` with its attachments.
async fn export_pg(fx: &Fixture) -> Vec<u8> {
    let row = fx.test.app.catalog_row("pg").await.unwrap().unwrap();
    let db = fx.test.app.catalog_db(&row).await.unwrap();
    let audit = AuditActor::cli();
    let (bytes, _generation) = export_with(
        &db,
        "pg",
        Vec::new(),
        &ExportOptions {
            audit: &audit,
            now: chrono::Utc::now(),
            expect_catalog_id: None,
            blob_timeout: std::time::Duration::from_secs(300),
        },
        Some(fx.test.app.buckets()),
    )
    .await
    .unwrap();
    bytes
}

#[tokio::test(flavor = "multi_thread")]
async fn an_export_holds_the_bytes_and_a_round_trip_keeps_the_digests() {
    let fx = fixture(|_| {}).await;
    let bytes: Vec<u8> = (0..=255u8).cycle().take(300_000).collect();
    let archive = gz(&[
        ("a.md", NOTE.as_bytes()),
        ("AGENTS.md", b"# Agents\n"),
        ("a.files/blob.bin", &bytes),
    ]);
    run(&fx, &archive).await.unwrap();
    let manifest_before = content_of(&fx, "a.files/blob.bin").await.unwrap();

    let exported = export_pg(&fx).await;
    let back = spooled(&exported);

    let mut spool = back.attachments.into_iter();
    let (path, mut file) = spool.next().expect("one attachment");
    assert_eq!(path, "a.files/blob.bin");
    let mut read = Vec::new();
    std::io::Read::read_to_end(&mut file.file, &mut read).unwrap();
    assert_eq!(read, bytes);
    assert_eq!(file.len, bytes.len() as u64);
    // The manifest is not an archive entry: the bytes are.
    assert!(!back.files.contains_key("a.files/blob.bin"));
    run(&fx, &exported).await.unwrap();
    assert_eq!(
        content_of(&fx, "a.files/blob.bin").await.unwrap(),
        manifest_before
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_export_of_a_purged_attachment_is_its_tombstone_bytes() {
    let fx = fixture(|_| {}).await;
    let json = tombstone("image/png", 9, 77);
    let archive = gz(&[
        ("a.md", NOTE.as_bytes()),
        ("AGENTS.md", b"# Agents\n"),
        ("a.files/old.png.purged.json", &json),
    ]);
    run(&fx, &archive).await.unwrap();

    let back = spooled(&export_pg(&fx).await);

    assert!(back.attachments.is_empty());
    assert_eq!(back.files["a.files/old.png.purged.json"].content, json);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_replace_import_counts_the_blobs_old_revisions_retain() {
    let fx = fixture(|_| {}).await;
    run(
        &fx,
        &gz(&[
            ("a.md", NOTE.as_bytes()),
            ("AGENTS.md", b"# Agents\n"),
            ("a.files/x.txt", b"first version bytes\n"),
        ]),
    )
    .await
    .unwrap();
    // Room for one 20-byte blob and a little more, not for two.
    catalogs::set_attachment_quota(
        fx.test.app.accounts().executor(),
        "pg",
        Some(30),
        &AuditActor::cli(),
        chrono::Utc::now(),
    )
    .await
    .unwrap();

    let error = run(
        &fx,
        &gz(&[
            ("a.md", NOTE.as_bytes()),
            ("AGENTS.md", b"# Agents\n"),
            ("a.files/x.txt", b"second version byte\n"),
        ]),
    )
    .await
    .unwrap_err();

    assert_eq!(error.kind(), "AttachmentQuotaExceeded");
    assert_eq!(fx.count("attachment_blobs").await, 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn two_hundred_text_attachments_import_and_land_in_the_search_table() {
    let fx = fixture(|_| {}).await;
    let names: Vec<String> = (0..200)
        .map(|index| format!("a.files/t{index}.txt"))
        .collect();
    let bodies: Vec<Vec<u8>> = (0..200)
        .map(|index| format!("text number {index} {}\n", "word ".repeat(200)).into_bytes())
        .collect();
    let mut entries: Vec<(&str, &[u8])> =
        vec![("a.md", NOTE.as_bytes()), ("AGENTS.md", b"# Agents\n")];
    entries.extend(
        names
            .iter()
            .zip(&bodies)
            .map(|(name, body)| (name.as_str(), body.as_slice())),
    );

    let report = run(&fx, &gz(&entries)).await.unwrap();

    assert_eq!(report.added.len(), 200);
    assert_eq!(fx.count("attachment_blobs").await, 200);
    // `prepare` keeps no text in memory (`Prepared` has no text field); the
    // text rows are written after the commit.
    assert_eq!(fx.count("attachment_text").await, 200);
}

#[tokio::test(flavor = "multi_thread")]
async fn imported_blobs_are_published_and_survive_the_sweep() {
    let fx = fixture(|_| {}).await;
    run(
        &fx,
        &gz(&[
            ("a.md", NOTE.as_bytes()),
            ("AGENTS.md", b"# Agents\n"),
            ("a.files/keep.txt", b"keep me\n"),
        ]),
    )
    .await
    .unwrap();
    let objects = fx.objects();
    age_everything(&fx).await;

    let swept = sweep_once(&fx).await;

    assert_eq!(swept.blobs, 0);
    assert_eq!(fx.count("attachment_blobs").await, 1);
    assert_eq!(fx.objects(), objects);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_multi_file_import_commits_nothing_and_its_objects_are_swept() {
    let fx = fixture(|_| {}).await;
    let app = &fx.test.app;
    let row = app.catalog_row("pg").await.unwrap().unwrap();
    ensure_ready(app, &row).await.unwrap();
    let db = app.catalog_db(&row).await.unwrap();
    let audit = AuditActor::cli();
    let options = ImportOptions {
        replace: true,
        scope: ImportScope::Everything,
        expect_generation: None,
        expect_catalog_id: None,
        actor: "test/import",
        audit: &audit,
        now: chrono::Utc::now(),
    };
    let archive = gz(&[
        ("a.md", NOTE.as_bytes()),
        ("AGENTS.md", b"# Agents\n"),
        ("a.files/one.txt", b"one\n"),
        ("a.files/two.txt", b"two\n"),
        ("a.files/three.txt", b"three\n"),
    ]);
    let before = (live_paths(&fx.pool()).await, generation(&fx).await);
    let (mut attach, files) =
        crate::attachments::import::testing_prepare(app, &row, spooled(&archive))
            .await
            .unwrap();
    attach.fault = Some(Box::new(|| {
        Err(OkfError::Refused {
            reason: "the third file failed".to_string(),
        })
    }));

    let result = import_with(&db, "pg", files, &mut attach, &options).await;

    assert!(result.is_err());
    assert_eq!(
        (live_paths(&fx.pool()).await, generation(&fx).await),
        before
    );
    assert_eq!(fx.count("attachment_blobs").await, 0);
    assert_eq!(fx.count("attachment_uploads").await, 3);
    assert!(fx.objects() > 0, "the promoted objects wait for the sweep");
    age_everything(&fx).await;

    let swept = sweep_once(&fx).await;

    assert_eq!(swept.stale_intents, 3);
    assert_eq!(fx.count("attachment_uploads").await, 0);
    assert_eq!(fx.objects(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_import_holding_the_readiness_row_makes_the_transition_wait_and_fail() {
    let fx = fixture(|_| {}).await;
    let app = Arc::clone(&fx.test.app);
    let row = app.catalog_row("pg").await.unwrap().unwrap();
    let db = app.catalog_db(&row).await.unwrap();
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<()>();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let importing = tokio::spawn(async move {
        let audit = AuditActor::cli();
        let options = ImportOptions {
            replace: true,
            scope: ImportScope::Everything,
            expect_generation: None,
            expect_catalog_id: None,
            actor: "test/import",
            audit: &audit,
            now: chrono::Utc::now(),
        };
        let files = spooled(&gz(&[
            ("a.md", NOTE.as_bytes()),
            ("AGENTS.md", b"# Agents\n"),
            ("a.files/ordinary.png", b"an ordinary file\n"),
        ]))
        .into_files()
        .unwrap();
        // Prepared as not ready: today's rules for every path.
        let mut attach = AttachmentImport::plain(false);
        attach.after_lock = Some(Box::new(move || {
            let _ = entered_tx.send(());
            // The import holds its locks until the test lets go.
            tokio::task::block_in_place(|| release_rx.recv()).ok();
            Ok(())
        }));
        import_with(&db, "pg", files, &mut attach, &options).await
    });
    tokio::time::timeout(std::time::Duration::from_secs(30), entered_rx)
        .await
        .expect("the import reached its lock")
        .unwrap();
    let marking_app = app.clone();
    let marking_row = row.clone();
    let mut marking = tokio::spawn(async move { try_mark_ready(&marking_app, &marking_row).await });

    // The transition waits for the import's locks.
    let waited = tokio::time::timeout(std::time::Duration::from_millis(500), &mut marking).await;
    assert!(waited.is_err(), "the transition must wait for the import");
    release_tx.send(()).unwrap();
    let imported = tokio::time::timeout(std::time::Duration::from_secs(30), importing)
        .await
        .expect("the import finished")
        .unwrap();
    let marked = tokio::time::timeout(std::time::Duration::from_secs(30), marking)
        .await
        .expect("the transition finished")
        .unwrap()
        .unwrap();

    assert!(imported.is_ok(), "{imported:?}");
    // It sees the ordinary `.files/` document the import wrote, and stays not ready.
    assert!(
        matches!(&marked, Readiness::Blocked { paths } if paths == &["a.files/ordinary.png"]),
        "{marked:?}"
    );
}

/// Two contents whose lock keys sort the other way round in catalog `second`
/// than in catalog `first`.
///
/// A key is the digest's first four bytes XORed with the catalog id, so two
/// catalogs with nearby ids invert the order of digests that agree on all but
/// their lowest bits: those take about 2^15 candidates to meet.
fn inverted_pair(first: i64, second: i64) -> (Vec<u8>, Vec<u8>) {
    use crate::attachments::digest_lock_key;
    let mut seen: std::collections::HashMap<u32, Vec<(Vec<u8>, Digest)>> =
        std::collections::HashMap::new();
    for index in 0..2_000_000u32 {
        let content = format!("inversion candidate {index}\n").into_bytes();
        let digest = digest_of(&content);
        let bytes = digest.as_bytes();
        let near = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) >> 4;
        let group = seen.entry(near).or_default();
        for (other, other_digest) in group.iter() {
            let before = |catalog| {
                digest_lock_key(catalog, other_digest) < digest_lock_key(catalog, &digest)
            };
            if before(first) != before(second) {
                return (other.clone(), content);
            }
        }
        group.push((content, digest));
    }
    panic!("no inverted pair among the candidates");
}

#[tokio::test(flavor = "multi_thread")]
async fn two_catalog_imports_with_inverted_lock_keys_do_not_deadlock() {
    let fx = fixture(|_| {}).await;
    let new = catalogs::NewCatalog {
        name: "other",
        display_name: &crate::labels::DisplayName::default(),
        description: "",
        owner_team: crate::db::TEST_TEAM,
    };
    catalogs::create(
        fx.test.app.accounts().executor(),
        &new,
        &AuditActor::cli(),
        chrono::Utc::now(),
    )
    .await
    .unwrap();
    let first = fx.test.app.catalog_row("pg").await.unwrap().unwrap().id;
    let second = fx.test.app.catalog_row("other").await.unwrap().unwrap().id;
    let (left, right) = inverted_pair(first, second);
    let archive = gz(&[
        ("a.md", NOTE.as_bytes()),
        ("AGENTS.md", b"# Agents\n"),
        ("a.files/left.txt", &left),
        ("a.files/right.txt", &right),
    ]);

    let both = tokio::time::timeout(std::time::Duration::from_secs(60), async {
        tokio::join!(run_in(&fx, "pg", &archive), run_in(&fx, "other", &archive))
    })
    .await
    .expect("neither import deadlocked");

    assert!(both.0.is_ok(), "{:?}", both.0);
    assert!(both.1.is_ok(), "{:?}", both.1);
    // One blob row per digest per catalog.
    assert_eq!(fx.count("attachment_blobs").await, 4);
}

/// The quota that leaves room for one 18-byte blob but not two.
async fn allow_one_blob(fx: &Fixture) {
    catalogs::set_attachment_quota(
        fx.test.app.accounts().executor(),
        "pg",
        Some(30),
        &AuditActor::cli(),
        chrono::Utc::now(),
    )
    .await
    .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn an_import_racing_a_publish_cannot_exceed_the_quota() {
    // Both orders; whichever commits second sees the first's bytes under the
    // catalog lock and is refused.
    let fx = fixture(|_| {}).await;
    allow_one_blob(&fx).await;
    stage(&fx, "staged.txt", b"staged attachment\n").await;
    let imported = run(
        &fx,
        &gz(&[
            ("a.md", NOTE.as_bytes()),
            ("AGENTS.md", b"# Agents\n"),
            ("a.files/imported.txt", b"imported attachm\n"),
        ]),
    )
    .await;
    assert!(imported.is_ok(), "{imported:?}");
    let published = publish_it(&fx).await.unwrap_err();
    assert_eq!(published.kind(), "AttachmentQuotaExceeded");

    let other = fixture(|_| {}).await;
    allow_one_blob(&other).await;
    stage(&other, "staged.txt", b"staged attachment\n").await;
    publish_it(&other).await.unwrap();
    let refused = run(
        &other,
        &gz(&[
            ("a.md", NOTE.as_bytes()),
            ("AGENTS.md", b"# Agents\n"),
            ("a.files/imported.txt", b"imported attachm\n"),
        ]),
    )
    .await
    .unwrap_err();
    assert_eq!(refused.kind(), "AttachmentQuotaExceeded");
    assert_eq!(other.count("attachment_blobs").await, 1);
}

/// The import's lint report sees the attachments it commits: a concept that
/// links its own imported attachment has no broken link.
#[tokio::test(flavor = "multi_thread")]
async fn a_link_to_an_imported_attachment_is_not_reported_broken() {
    let fx = fixture(|_| {}).await;
    let linking = "---\ntype: Note\ntitle: A\ndescription: A note.\n---\n# A\n\nSee [the file](a.files/x.txt).\n";
    let archive = gz(&[
        ("a.md", linking.as_bytes()),
        ("AGENTS.md", b"# Agents\n"),
        ("a.files/x.txt", b"attached\n"),
    ]);

    let report = run(&fx, &archive).await.unwrap();

    let broken: Vec<_> = report
        .lint
        .errors
        .iter()
        .chain(&report.lint.warnings)
        .filter(|finding| format!("{finding:?}").contains("broken-link"))
        .collect();
    assert!(broken.is_empty(), "{broken:?}");
    assert_eq!(report.added, ["a.files/x.txt"]);
}

/// Options for a replace import of everything, as the tests below use.
fn replace_options(audit: &AuditActor) -> ImportOptions<'_> {
    ImportOptions {
        replace: true,
        scope: ImportScope::Everything,
        expect_generation: None,
        expect_catalog_id: None,
        actor: "test/import",
        audit,
        now: chrono::Utc::now(),
    }
}

/// The in-transaction quota re-check, isolated: the import is prepared while
/// the quota has room, a publish then takes the room, and committing the
/// already-prepared import is refused with nothing of it left behind.
#[tokio::test(flavor = "multi_thread")]
async fn a_prepared_import_is_refused_when_a_publish_took_the_quota_meanwhile() {
    let fx = fixture(|_| {}).await;
    let app = &fx.test.app;
    allow_one_blob(&fx).await;
    let row = app.catalog_row("pg").await.unwrap().unwrap();
    let db = app.catalog_db(&row).await.unwrap();
    let audit = AuditActor::cli();
    let options = replace_options(&audit);
    let archive = gz(&[
        ("a.md", NOTE.as_bytes()),
        ("AGENTS.md", b"# Agents\n"),
        ("a.files/imported.txt", b"imported attachm\n"),
    ]);
    // Prepared while the quota has room: the early check passes.
    let mut prepared = crate::attachments::import::testing_prepare(app, &row, spooled(&archive))
        .await
        .expect("prepared");
    stage(&fx, "staged.txt", b"staged attachment\n").await;
    publish_it(&fx).await.unwrap();
    let before = (live_paths(&fx.pool()).await, generation(&fx).await);
    let blobs = fx.count("attachment_blobs").await;

    let refused = import_with(&db, "pg", prepared.1, &mut prepared.0, &options).await;

    assert!(
        matches!(refused, Err(OkfError::AttachmentQuotaExceeded { .. })),
        "{refused:?}"
    );
    assert_eq!(
        (live_paths(&fx.pool()).await, generation(&fx).await),
        before
    );
    assert_eq!(fx.count("attachment_blobs").await, blobs);
    assert_eq!(content_of(&fx, "a.files/imported.txt").await, None);
}

/// The in-transaction orphan re-check, isolated: the documents handed to the
/// transaction no longer hold an attachment's concept, whatever the early
/// check saw.
#[tokio::test(flavor = "multi_thread")]
async fn a_prepared_import_whose_concept_is_gone_is_refused_in_the_transaction() {
    let fx = fixture(|_| {}).await;
    let app = &fx.test.app;
    let row = app.catalog_row("pg").await.unwrap().unwrap();
    let db = app.catalog_db(&row).await.unwrap();
    let audit = AuditActor::cli();
    let options = replace_options(&audit);
    let archive = gz(&[
        ("a.md", NOTE.as_bytes()),
        ("AGENTS.md", b"# Agents\n"),
        ("a.files/x.txt", b"orphan to be\n"),
    ]);
    ensure_ready(app, &row).await.unwrap();
    let mut prepared = crate::attachments::import::testing_prepare(app, &row, spooled(&archive))
        .await
        .expect("prepared");
    prepared.1.remove("a.md");
    let before = (live_paths(&fx.pool()).await, generation(&fx).await);

    let refused = import_with(&db, "pg", prepared.1, &mut prepared.0, &options).await;

    assert!(
        matches!(refused, Err(OkfError::ImportRefused { .. })),
        "{refused:?}"
    );
    assert_eq!(
        (live_paths(&fx.pool()).await, generation(&fx).await),
        before
    );
    assert_eq!(content_of(&fx, "a.files/x.txt").await, None);
}

/// The command line's export goes through a temporary file in the spool
/// directory, not a `Vec`: a directory that cannot hold it fails the export,
/// and a good one gives back the same archive, rewound, with its length.
#[tokio::test(flavor = "multi_thread")]
async fn the_command_line_export_spools_to_a_file_not_to_memory() {
    use std::io::Read as _;
    let fx = fixture(|_| {}).await;
    run(
        &fx,
        &gz(&[
            ("a.md", NOTE.as_bytes()),
            ("AGENTS.md", b"# Agents\n"),
            ("a.files/x.txt", b"bytes\n"),
        ]),
    )
    .await
    .unwrap();
    let row = fx.test.app.catalog_row("pg").await.unwrap().unwrap();
    let db = fx.test.app.catalog_db(&row).await.unwrap();
    let audit = AuditActor::cli();
    let options = ExportOptions {
        audit: &audit,
        now: chrono::Utc::now(),
        expect_catalog_id: None,
        blob_timeout: std::time::Duration::from_secs(300),
    };
    let buckets = Some(fx.test.app.buckets());
    let missing = fx.dir.path().join("no-such-dir");

    let refused = export_spooled(&db, "pg", &missing, &options, buckets).await;
    let (mut file, length, _generation) =
        export_spooled(&db, "pg", fx.dir.path(), &options, buckets)
            .await
            .unwrap();

    assert!(matches!(refused, Err(OkfError::Io { .. })), "{refused:?}");
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).unwrap();
    assert_eq!(bytes.len() as u64, length);
    let files = read_tarball_spooled(bytes.as_slice(), u64::MAX, fx.dir.path())
        .unwrap()
        .into_files()
        .unwrap();
    assert_eq!(files["a.files/x.txt"].content, b"bytes\n");
}

/// Sets its flag when dropped, so a test can see a resource was released.
struct DropFlag(Arc<std::sync::atomic::AtomicBool>);

impl Drop for DropFlag {
    fn drop(&mut self) {
        self.0.store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

/// The export's output: takes bytes, and reports when it is dropped.
struct WatchedSpool(#[allow(dead_code, reason = "held only for its drop")] DropFlag);

impl std::io::Write for WatchedSpool {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// A bucket whose objects stream one chunk and then stall for good, holding a
/// flag that is set when the stream is dropped.
#[derive(Debug)]
struct StalledBucket {
    /// Stall `get_stream` itself, before any stream exists.
    stall_open: bool,
    opened: Arc<std::sync::atomic::AtomicBool>,
    stream_dropped: Arc<std::sync::atomic::AtomicBool>,
}

#[async_trait::async_trait]
impl crate::attachments::store::AttachmentStore for StalledBucket {
    async fn put_stream(
        &self,
        _key: &crate::attachments::store::ObjectKey,
        _body: crate::attachments::store::BodyStream,
        _max: u64,
    ) -> Result<(Digest, u64), crate::attachments::store::AttachmentError> {
        unreachable!("an export never writes")
    }

    async fn promote(
        &self,
        _from: &crate::attachments::store::ObjectKey,
        _to: &crate::attachments::store::ObjectKey,
    ) -> Result<(), crate::attachments::store::AttachmentError> {
        unreachable!("an export never writes")
    }

    async fn head(
        &self,
        _key: &crate::attachments::store::ObjectKey,
    ) -> Result<Option<u64>, crate::attachments::store::AttachmentError> {
        unreachable!("an export reads no head")
    }

    async fn get_stream(
        &self,
        _key: &crate::attachments::store::ObjectKey,
    ) -> Result<crate::attachments::store::BodyStream, crate::attachments::store::AttachmentError>
    {
        self.opened.store(true, std::sync::atomic::Ordering::SeqCst);
        if self.stall_open {
            // The open never answers; dropping this future sets the flag.
            let _held = DropFlag(Arc::clone(&self.stream_dropped));
            std::future::pending::<()>().await;
        }
        let guard = DropFlag(Arc::clone(&self.stream_dropped));
        // One chunk, then a future that never completes: a bucket paused
        // mid-body. The state carries the flag, so dropping the stream sets it.
        Ok(Box::pin(futures_util::stream::unfold(
            (guard, false),
            |(guard, sent)| async move {
                if sent {
                    std::future::pending::<()>().await;
                }
                Some((Ok(bytes::Bytes::from_static(b"by")), (guard, true)))
            },
        )))
    }

    async fn delete_all_versions(
        &self,
        _key: &crate::attachments::store::ObjectKey,
    ) -> Result<(), crate::attachments::store::AttachmentError> {
        unreachable!("an export never deletes")
    }

    async fn presign_get(
        &self,
        _key: &crate::attachments::store::ObjectKey,
        _signed_at: chrono::DateTime<chrono::Utc>,
        _ttl: std::time::Duration,
        _disposition: &str,
    ) -> Result<Option<url::Url>, crate::attachments::store::AttachmentError> {
        unreachable!("an export never presigns")
    }

    async fn sweep_tmp(
        &self,
        _older_than: chrono::DateTime<chrono::Utc>,
    ) -> Result<crate::attachments::store::TmpSweep, crate::attachments::store::AttachmentError>
    {
        unreachable!("an export never sweeps")
    }
}

/// Dropping an export that waits on a bucket stalled mid-body (the route's
/// timeout, a client that left) releases the bucket's stream and the spool
/// writer within a bounded time, instead of leaving the blocking writer
/// parked on the bucket (issue #1510).
#[tokio::test(flavor = "multi_thread")]
async fn dropping_an_export_stalled_on_a_bucket_releases_the_stream_and_the_spool() {
    drop_a_stalled_export(false).await;
}

/// The same when the bucket never answers `get_stream` at all: cancelling the
/// open must end the writer's read with an error `std::io::copy` does not
/// retry, so the writer and spool are released (review of PR #1511).
#[tokio::test(flavor = "multi_thread")]
async fn dropping_an_export_whose_bucket_stalls_the_open_releases_the_spool() {
    drop_a_stalled_export(true).await;
}

/// Starts an export over a stalled bucket, drops it, and waits for the
/// bucket's stream (or pending open) and the spool writer to be released.
async fn drop_a_stalled_export(stall_open: bool) {
    use std::sync::atomic::{AtomicBool, Ordering};
    let fx = fixture(|_| {}).await;
    run(
        &fx,
        &gz(&[
            ("a.md", NOTE.as_bytes()),
            ("AGENTS.md", b"# Agents\n"),
            ("a.files/x.txt", b"bytes\n"),
        ]),
    )
    .await
    .unwrap();
    let row = fx.test.app.catalog_row("pg").await.unwrap().unwrap();
    let db = fx.test.app.catalog_db(&row).await.unwrap();
    let audit = AuditActor::cli();
    let options = ExportOptions {
        audit: &audit,
        now: chrono::Utc::now(),
        expect_catalog_id: None,
        // Far past the test: only the cancellation can end the read.
        blob_timeout: std::time::Duration::from_secs(3600),
    };
    let opened = Arc::new(AtomicBool::new(false));
    let stream_dropped = Arc::new(AtomicBool::new(false));
    let spool_dropped = Arc::new(AtomicBool::new(false));
    let store = Arc::new(StalledBucket {
        stall_open,
        opened: Arc::clone(&opened),
        stream_dropped: Arc::clone(&stream_dropped),
    });
    let exporting = crate::store::export::export_through(
        &db,
        "pg",
        WatchedSpool(DropFlag(Arc::clone(&spool_dropped))),
        &options,
        |_row| async move {
            Ok(crate::attachments::ingest::BucketHandle {
                store,
                prefix: String::new(),
                name: crate::attachments::buckets::BucketName::default_bucket(),
            })
        },
    );

    // The caller gives up while the stream is stalled mid-body.
    let waited = tokio::time::timeout(std::time::Duration::from_millis(1500), exporting).await;

    assert!(waited.is_err(), "the export was waiting on the bucket");
    assert!(opened.load(Ordering::SeqCst), "the blob was being read");
    let limit = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !(stream_dropped.load(Ordering::SeqCst) && spool_dropped.load(Ordering::SeqCst)) {
        assert!(
            std::time::Instant::now() < limit,
            "stream dropped: {}, spool dropped: {}",
            stream_dropped.load(Ordering::SeqCst),
            spool_dropped.load(Ordering::SeqCst)
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

/// A bucket that stalls mid-body cannot hold an export past `blob_timeout`:
/// the export fails with an I/O error and releases the stream.
#[tokio::test(flavor = "multi_thread")]
async fn an_export_stalled_on_a_bucket_fails_at_the_blob_timeout() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let fx = fixture(|_| {}).await;
    run(
        &fx,
        &gz(&[
            ("a.md", NOTE.as_bytes()),
            ("AGENTS.md", b"# Agents\n"),
            ("a.files/x.txt", b"bytes\n"),
        ]),
    )
    .await
    .unwrap();
    let row = fx.test.app.catalog_row("pg").await.unwrap().unwrap();
    let db = fx.test.app.catalog_db(&row).await.unwrap();
    let audit = AuditActor::cli();
    let options = ExportOptions {
        audit: &audit,
        now: chrono::Utc::now(),
        expect_catalog_id: None,
        blob_timeout: std::time::Duration::from_millis(300),
    };
    let stream_dropped = Arc::new(AtomicBool::new(false));
    let store = Arc::new(StalledBucket {
        stall_open: false,
        opened: Arc::new(AtomicBool::new(false)),
        stream_dropped: Arc::clone(&stream_dropped),
    });

    let outcome = tokio::time::timeout(
        std::time::Duration::from_secs(20),
        crate::store::export::export_through(&db, "pg", Vec::new(), &options, |_row| async move {
            Ok(crate::attachments::ingest::BucketHandle {
                store,
                prefix: String::new(),
                name: crate::attachments::buckets::BucketName::default_bucket(),
            })
        }),
    )
    .await
    .expect("the export ended at the blob timeout");

    assert!(matches!(outcome, Err(OkfError::Io { .. })), "{outcome:?}");
    assert!(stream_dropped.load(Ordering::SeqCst));
}

#[tokio::test(flavor = "multi_thread")]
async fn imported_text_whose_tsvector_is_too_long_keeps_a_searchable_prefix() {
    let fx = fixture(|_| {}).await;
    let text = high_vocabulary_text(116_000);
    assert!(text.len() < 1 << 20, "the text is within text_capture_max");
    let archive = gz(&[
        ("a.md", NOTE.as_bytes()),
        ("AGENTS.md", b"# Agents\n"),
        ("a.files/vocab.txt", text.as_bytes()),
        ("a.files/small.txt", b"hello attachments\n"),
    ]);

    let report = run(&fx, &archive).await.expect("the import is not refused");

    assert_eq!(report.added.len(), 2);
    assert_eq!(fx.count("attachment_blobs").await, 2);
    assert_eq!(fx.count("attachment_text").await, 2);
    let kept: String = sqlx::query_scalar(
        "SELECT text FROM attachment_text WHERE tsv @@ plainto_tsquery('simple', $1)",
    )
    .bind(text.split(' ').next().unwrap())
    .fetch_one(&fx.pool())
    .await
    .expect("search finds a word of the prefix");
    assert!(!kept.is_empty() && kept.len() < text.len());
}
