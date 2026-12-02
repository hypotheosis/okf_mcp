//! Every analysis skips attachment documents, as it skips any file that is
//! not markdown (attachments plan, Task 3).
//!
//! A snapshot lists markdown files only, so none holds an attachment yet. To
//! check the skip anyway, each test builds the same catalog twice: once
//! without a file at an attachment path, and once with a markdown file there
//! that is full of material the analyses report (a broken link, a title that
//! matches the search, a concept's frontmatter), re-labelled as an attachment
//! with [`Snapshot::recast_as_attachment`]. The two must give the same answer.

use chrono::{TimeZone, Utc};

use crate::okf::analysis::links::links_report;
use crate::okf::analysis::lint::lint;
use crate::okf::analysis::oldest::{oldest, OldestQuery};
use crate::okf::analysis::sprawl::{sprawl, SprawlQuery};
use crate::okf::search::{search, SearchQuery};
use crate::okf::snapshot::{DocKind, Snapshot};
use crate::okf::workspace::MemWorkspace;

/// The attachment's path in the second catalog.
const ATTACHMENT: &str = "notes/topic.files/zebra.md";

/// The catalog's ordinary files.
const ORDINARY: [(&str, &str); 3] = [
    ("index.md", "# Home\n\n- [Topic](notes/topic.md)\n"),
    ("notes/index.md", "# Notes\n\n- [Topic](topic.md)\n"),
    (
        "notes/topic.md",
        "---\ntype: Note\ntitle: Topic\n---\nAbout [home](/index.md).\n",
    ),
];

/// What would give findings if the attachment were a concept.
const BAIT: &str = "---\ntype: Note\ntitle: Zebra crossing\nstatus: draft\n---\n\
                    # Zebra crossing\n\nSee [nothing](missing.md#nowhere) and [topic](topic.md).\n";

/// The catalog without and with the attachment.
fn snapshots() -> (Snapshot, Snapshot) {
    let without = Snapshot::build(&MemWorkspace::from_files(ORDINARY)).unwrap();
    let mut files = ORDINARY.to_vec();
    files.push((ATTACHMENT, BAIT));
    let with = Snapshot::build(&MemWorkspace::from_files(files)).unwrap();
    // Arrange check: as markdown, the file is a concept the analyses see.
    assert_eq!(with.get(ATTACHMENT).unwrap().kind(), DocKind::Concept);
    (without, with.recast_as_attachment(ATTACHMENT))
}

fn now() -> chrono::DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 1, 12, 0, 0).unwrap()
}

#[test]
fn analyses_skip_attachment_documents() {
    // Arrange
    let (without, with) = snapshots();
    assert_eq!(with.get(ATTACHMENT).unwrap().kind(), DocKind::Attachment);

    // Act and assert: lint, links, sprawl, oldest and search each answer as
    // if the file were absent.
    assert_eq!(
        json(&lint(&with, now(), None)),
        json(&lint(&without, now(), None)),
        "lint"
    );
    for mentions in [false, true] {
        assert_eq!(
            json(&links_report(&with, mentions)),
            json(&links_report(&without, mentions)),
            "links, mentions {mentions}"
        );
    }
    let sprawl_of = |snapshot: &Snapshot| {
        sprawl(
            snapshot,
            SprawlQuery {
                concept: None,
                n: 50,
            },
        )
        .unwrap()
    };
    assert_eq!(
        json(&sprawl_of(&with)),
        json(&sprawl_of(&without)),
        "sprawl"
    );
    let oldest_of = |snapshot: &Snapshot| {
        oldest(
            snapshot,
            now(),
            OldestQuery {
                n: 50,
                open_questions_only: false,
            },
        )
    };
    assert_eq!(
        json(&oldest_of(&with)),
        json(&oldest_of(&without)),
        "oldest"
    );
    let found = |snapshot: &Snapshot| -> Vec<String> {
        search(snapshot, &SearchQuery::new("zebra"))
            .into_iter()
            .map(|hit| hit.path)
            .collect()
    };
    assert_eq!(found(&without), Vec::<String>::new());
    assert_eq!(found(&with), Vec::<String>::new(), "search");
}

#[test]
fn an_attachment_is_not_in_the_link_graph_and_gives_no_backlinks() {
    let (without, with) = snapshots();

    let doc = with.get(ATTACHMENT).unwrap();

    assert!(!doc.in_link_graph());
    assert_eq!(
        with.backlinks("notes/topic.md"),
        without.backlinks("notes/topic.md")
    );
}

/// A report as the JSON it would print, so reports compare by their content.
fn json<T: serde::Serialize>(value: &T) -> String {
    serde_json::to_string(value).expect("a report serializes")
}
