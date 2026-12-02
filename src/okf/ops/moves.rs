//! `move_concept`: port of `okf.py`'s `cmd_mv` (`:1524`). A concept moves
//! to a new path: its folder listing goes with it, and every link into the
//! old path is rewritten ([`rewrite_links`]).
//!
//! What publish replays (plan Decision 1): the old folder's [`ReplayOp::Unlist`],
//! the new folder's `ensure_index` and [`ReplayOp::ListBullet`], and the
//! [`ReplayOp::Relink`] of every `index.md` and `log.md` whose links
//! changed. The moved concept and every other file whose links changed are
//! free edits. The old path is removed, which `write::apply` stores as a
//! deletion.
//!
//! In a ready catalog (plan decision P9) the concept's attachments, the files
//! in its `<stem>.files/` folder, move with it, their manifests untouched, so
//! every attachment's bytes stay reachable under the new path; links into them
//! are rewritten as links into the concept are, in the same pass (plan Task
//! 11). [`move_attachment`] moves one attachment alone.
//!
//! Divergences from `okf.py` (each where `okf.py` crashes):
//! - an unlisted concept whose frontmatter does not parse is
//!   [`OkfError::FrontmatterParse`] when its new listing is built (`okf.py`
//!   raises `YamlError`);
//! - a move into the root of a catalog without a root `index.md` is
//!   [`OkfError::NotFound`] (`okf.py`: `FileNotFoundError`).
//! - a target below an existing file is [`OkfError::InvalidPath`] "a parent
//!   component is a file", before anything is written (`okf.py`'s
//!   `os.makedirs` raises `FileExistsError`).
//!
//! `okf.py` runs `git mv` for a tracked file and `os.rename` otherwise;
//! [`MemWorkspace::rename`] keeps the bytes and execute bit, as both do.

use crate::attachments::manifest::{AttachmentName, AttachmentPath};
use crate::error::OkfError;
use crate::okf::doc::Doc;
use crate::okf::markdown::{encode_link_path, resolve_link};
use crate::okf::ops::log_index::{check_new_folder, collapse_whitespace};
use crate::okf::ops::relink::{rewrite_links, rewrite_links_many, Moved, Redirect};
use crate::okf::ops::replay::{insert_index_bullet_text, unlist_listing, ReplayOp, Unlisted};
use crate::okf::ops::{ensure_folder_index, AttachmentAuthority, OpOutcome};
use crate::okf::paths::{
    basename, dirname, files_directory, in_files_tree, join, new_concept_path, resolve_concept,
};
use crate::okf::pystr::py_truthy_str;
use crate::okf::workspace::{MemWorkspace, Workspace};

/// Port of `cmd_mv`: moves a concept and rewrites every link to it.
///
/// # Arguments
/// * `workspace` - the catalog (the write path's scratch copy of an overlay).
/// * `old` - the concept, `/dir/x.md`, `dir/x` or `/dir/x`.
/// * `new` - its new path, with or without `.md` and a leading `/`.
/// * `folder_summary` - the summary of the new folder's listing in its
///   parent's index, instead of the TODO placeholder (issue #668); refused
///   when the new folder exists or is the root.
///
/// # Returns
/// The outcome: touched paths in `okf.py`'s order (the old path, now
/// removed, first), the replay ops of the index and log edits, the message
/// `moved /<old> -> /<new>`, and the notes (a non-kebab-case name, folder
/// indexes created).
///
/// # Errors
/// - As [`resolve_concept`] for `old`.
/// - As [`new_concept_path`] for `new` (outside the catalog, reserved,
///   machinery, taken).
/// - As [`MemWorkspace::check_placement`] for `new` (below a file).
/// - [`OkfError::Refused`] for a `folder_summary` whose folder exists.
/// - [`OkfError::FrontmatterParse`] for an unlisted concept whose
///   frontmatter does not parse.
/// - The workspace's read or write error.
///
/// The path checks come before anything is written. Run the op on a
/// scratch copy, as the write path does, and drop the copy on error.
#[tracing::instrument(level = "debug", skip_all)]
pub fn move_concept(
    workspace: &MemWorkspace,
    old: &str,
    new: &str,
    folder_summary: Option<&str>,
) -> Result<OpOutcome, OkfError> {
    let old = resolve_concept(workspace, old)?;
    let (new, note) = new_concept_path(workspace, new)?;
    // `new_concept_path` does not check placement: refuse a target below a
    // file here, naming it, before `ensure_index` writes anything.
    workspace.check_placement(&new)?;
    if folder_summary.is_some() {
        check_new_folder(workspace, dirname(&new))?;
    }
    let mut outcome = OpOutcome::default();
    // `Option` is iterable (zero or one item), so `extend` adds the note if any.
    outcome
        .notes
        .extend(note.map(|note| format!("note: {note}")));
    let (old_dir, new_dir) = (dirname(&old), dirname(&new));
    outcome.touch(&old);
    outcome.touch(&new);
    ensure_folder_index(workspace, new_dir, folder_summary, &mut outcome)?;

    // The old folder's listing travels with the concept, summary included.
    let old_index = join(old_dir, "index.md");
    let mut carried = None;
    if old_dir != new_dir && workspace.exists(&old_index) {
        let text = workspace.read_text(&old_index)?;
        if let Some(unlisted) = unlist_listing(workspace, &text, &old_index, &old) {
            workspace.write_atomic(&old_index, &unlisted.rest)?;
            let op = ReplayOp::Unlist {
                target: old.clone(),
                bullet: Some(unlisted.bullet.clone()),
            };
            outcome.record(&old_index, op);
            carried = Some(unlisted);
        }
    }

    workspace.rename(&old, &new)?;
    let carried_files = carry_attachments(workspace, &old, &new, &mut outcome)?;

    if old_dir != new_dir {
        let name = basename(&new);
        let bullet = match carried {
            Some(unlisted) => relinked_bullet(workspace, &unlisted, &old_index, &old, name),
            None => frontmatter_bullet(workspace, &new)?,
        };
        let new_index = join(new_dir, "index.md");
        let text = workspace.read_text(&new_index)?;
        // `okf.py` inserts without checking that the index lists it already
        // (plan Decision 15); the replay op skips an index that does.
        let listed = insert_index_bullet_text(&text, &bullet, None, false)
            .expect("without a section a bullet always finds a place");
        workspace.write_atomic(&new_index, &listed)?;
        let op = ReplayOp::ListBullet {
            target: new.clone(),
            bullet,
            section: None,
            create_section: false,
        };
        outcome.record(&new_index, op);
    }

    // The concept's links, then each carried attachment's (plan Task 11), in
    // one pass over the catalog: a link into `<old stem>.files/<name>` follows
    // the file, as a link into the concept follows the concept.
    let redirects: Vec<Redirect> = std::iter::once((old.clone(), new.clone()))
        .chain(carried_files)
        .map(|(from, to)| Redirect {
            from,
            to,
            anchors: None,
        })
        .collect();
    let moved = Moved {
        path: &new,
        written_at: &old,
    };
    let changed = rewrite_links_many(workspace, &redirects, Some(moved))?;
    outcome.record_rewrites_many(&changed);
    outcome.message = format!("moved /{old} -> /{new}");
    Ok(outcome)
}

/// Moves one attachment to another concept's `.files/` folder (plan Task 11),
/// keeping its manifest as it is (the same bytes, so the blob stays reachable
/// and is neither copied nor orphaned), and rewrites every link into it.
///
/// # Arguments
/// * `workspace` - the catalog (the write path's scratch copy of an overlay).
/// * `from` - the attachment's path, `<concept stem>.files/<name>`, with or
///   without a leading `/`.
/// * `to_concept` - the concept that receives it, `.md` optional, e.g.
///   `/infra/ntp`; it must exist.
/// * `filename` - the name it takes there (default: its own name).
///
/// # Returns
/// The outcome: the old path (removed), the new one, each file whose links
/// changed, the message `moved /<from> -> /<to>`, and the
/// [`AttachmentAuthority::Attachment`] authority.
///
/// # Errors
/// - [`OkfError::Refused`] in a catalog that is not ready for attachments,
///   when the file is already there, or when the target concept already has a
///   file of that name (a move never replaces one).
/// - [`OkfError::InvalidPath`] when `from` is not an attachment path, the
///   target concept is not a concept or sits in a `.files` folder, or the
///   name is not one valid segment.
/// - [`OkfError::NotFound`] when `from` or the concept does not exist.
/// - The workspace's read or write error.
///
/// The path checks come before anything is written. Run the op on a scratch
/// copy, as the write path does, and drop the copy on error.
#[tracing::instrument(level = "debug", skip_all)]
pub fn move_attachment(
    workspace: &MemWorkspace,
    from: &str,
    to_concept: &str,
    filename: Option<&str>,
) -> Result<OpOutcome, OkfError> {
    if !workspace.attachments_ready() {
        return Err(OkfError::Refused {
            reason: "this catalog is not prepared for attachments".to_string(),
        });
    }
    let source = AttachmentPath::parse(from).ok_or_else(|| OkfError::InvalidPath {
        path: from.to_string(),
        reason: "not an attachment path; expected `<concept stem>.files/<filename>`".to_string(),
    })?;
    let old = source.path();
    if !workspace.is_file(&old) {
        return Err(OkfError::NotFound {
            path: from.to_string(),
        });
    }
    // A file inside a `.files` folder cannot have attachments of its own:
    // refuse the reference as written (an attachment path is not a concept, so
    // it would otherwise read as not found), then the concept it resolves to.
    let no_attachments = |path: &str| OkfError::InvalidPath {
        path: path.to_string(),
        reason: "a file inside a `.files` folder cannot have attachments of its own".to_string(),
    };
    if in_files_tree(to_concept.trim_start_matches('/')) {
        return Err(no_attachments(to_concept));
    }
    let concept = resolve_concept(workspace, to_concept)?;
    if in_files_tree(&concept) {
        return Err(no_attachments(to_concept));
    }
    let name = match filename {
        Some(filename) => AttachmentName::new(filename)?,
        None => source.name().clone(),
    };
    let target = AttachmentPath::new(&concept, name)?;
    let new = target.path();
    if new == old {
        return Err(OkfError::Refused {
            reason: format!("/{old} is already there; give another concept or `filename`"),
        });
    }
    // A move never replaces: the file there has its own manifest and bytes.
    if workspace.exists(&new) {
        return Err(OkfError::Refused {
            reason: format!(
                "/{new} already exists; move_attachment never replaces a file, so give \
                 another `filename`"
            ),
        });
    }
    workspace.check_placement(&new)?;
    workspace.rename(&old, &new)?;
    let mut outcome = OpOutcome {
        attachment_authority: AttachmentAuthority::Attachment,
        ..OpOutcome::default()
    };
    outcome.touch(&old);
    outcome.touch(&new);
    let redirect = Redirect {
        from: old.clone(),
        to: new.clone(),
        anchors: None,
    };
    let changed = rewrite_links(workspace, &redirect, None)?;
    outcome.record_rewrites(&changed, &redirect);
    outcome.message = format!("moved /{old} -> /{new}");
    Ok(outcome)
}

/// In a ready catalog (plan decision P9), renames every path under the old
/// concept's `<stem>.files/` folder to the new concept's, rewriting no
/// content, so no attachment is left without its owning concept (plan Task 7).
/// The caller relinks the links into each moved file (plan Task 11). In a
/// catalog that is not ready it does nothing, as before.
///
/// # Arguments
/// * `workspace` - the scratch copy, the concept already renamed.
/// * `old` - the concept's old path.
/// * `new` - its new path.
/// * `outcome` - gets each old and new path as touched, and, only when
///   there were attachments, the [`AttachmentAuthority::Attachment`] authority.
///
/// # Returns
/// Each moved file as `(old path, new path)`.
///
/// # Errors
/// As [`MemWorkspace::rename`]: [`OkfError::AlreadyExists`] when the new
/// folder already holds a file of that name.
#[tracing::instrument(level = "trace", skip_all)]
fn carry_attachments(
    workspace: &MemWorkspace,
    old: &str,
    new: &str,
    outcome: &mut OpOutcome,
) -> Result<Vec<(String, String)>, OkfError> {
    if !workspace.attachments_ready() {
        return Ok(Vec::new());
    }
    let (old_folder, new_folder) = (files_directory(old), files_directory(new));
    let attachments = workspace.files_under(&old_folder);
    // The grant covers every path the op touches, so it is given only when
    // there are attachments to carry.
    if !attachments.is_empty() {
        outcome.attachment_authority = AttachmentAuthority::Attachment;
    }
    let mut carried = Vec::with_capacity(attachments.len());
    for from in attachments {
        // What follows the old folder's name (`/<name>`) stays the same.
        let to = format!("{new_folder}{}", &from[old_folder.len()..]);
        workspace.rename(&from, &to)?;
        outcome.touch(&from);
        outcome.touch(&to);
        carried.push((from, to));
    }
    Ok(carried)
}

/// The old listing with its link into `old` pointing at `name` instead, the
/// fragment kept: `cmd_mv`'s `LINK_RE.sub` over the carried bullet.
///
/// The links are the ones [`unlist_listing`] found with the code ranges of
/// the whole old index, so a link inside a code span that closes on a later
/// line is left alone. `okf.py` reads every `LINK_RE` match on the line; the
/// Rust side may diverge from the frozen `okf.py` here (issue #1196).
///
/// Only the destination (inside the `<` `>` of an angle-bracket link, whose
/// brackets are kept) is replaced, wherever the link's text repeats it.
#[tracing::instrument(level = "trace", skip_all)]
fn relinked_bullet(
    workspace: &dyn Workspace,
    unlisted: &Unlisted,
    index: &str,
    old: &str,
    name: &str,
) -> String {
    let bullet = unlisted.bullet.as_str();
    let mut out = String::with_capacity(bullet.len());
    let mut copied = 0;
    for link in &unlisted.links {
        // `is_none_or`: skip a link that does not resolve, or resolves elsewhere.
        if resolve_link(workspace, &link.target, index).is_none_or(|resolved| resolved.path != old)
        {
            continue;
        }
        let fragment = link
            .target
            .split_once('#')
            .map_or(String::new(), |(_, fragment)| format!("#{fragment}"));
        out.push_str(&bullet[copied..link.target_range.start]);
        out.push_str(&encode_link_path(name));
        out.push_str(&fragment);
        copied = link.target_range.end;
    }
    out.push_str(&bullet[copied..]);
    out
}

/// A listing built from the moved concept's frontmatter, for a concept its
/// old folder did not list: `* [<title, else the file stem>](<name>) -
/// <description, whitespace collapsed>`.
///
/// # Errors
/// [`OkfError::FrontmatterParse`] when the frontmatter does not parse; the
/// workspace's read error.
#[tracing::instrument(level = "trace", skip_all)]
fn frontmatter_bullet(workspace: &dyn Workspace, new: &str) -> Result<String, OkfError> {
    let data = Doc::from_text(new, &workspace.read_to_string(new)?).parse_checked()?;
    let name = basename(new);
    // `data.get("title") or basename[:-3]`, formatted with `str()`.
    let title = py_truthy_str(data.get("title"))
        .unwrap_or_else(|| name.strip_suffix(".md").unwrap_or(name).to_string());
    let description = py_truthy_str(data.get("description")).unwrap_or_default();
    Ok(format!(
        "* [{title}]({}) - {}",
        encode_link_path(name),
        collapse_whitespace(&description)
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::okf::markdown::find_links;
    use crate::okf::ops::log_index::FOLDER_NOTE;
    use crate::okf::ops::replay::replay;
    use std::collections::BTreeMap;

    const INFRA_INDEX: &str =
        "# Infra\n\n# Concepts\n\n* [Time](time.md) - the clock\n* [NTP](ntp.md) - sync\n";
    const ROOT_INDEX: &str = "# Root\n\n# Sections\n\n* [Infra](infra/) - systems\n";

    const FILES: [(&str, &str); 7] = [
        ("index.md", ROOT_INDEX),
        ("infra/index.md", INFRA_INDEX),
        (
            "infra/time.md",
            "---\ntype: System\ntitle: Time\n---\nSee [NTP](ntp.md).\n",
        ),
        (
            "infra/ntp.md",
            "---\ntype: System\ntitle: NTP\ndescription: How   hosts sync.\n---\n\
             Uses [time](/infra/time.md#ports).\n",
        ),
        (
            "infra/unlisted.md",
            "---\ntype: Note\ntitle: Unlisted\ndescription: Not   listed.\n---\nAlone.\n",
        ),
        ("people/index.md", "# People\n"),
        ("log.md", "# Log\n"),
    ];

    fn text(workspace: &MemWorkspace, path: &str) -> String {
        workspace.read_to_string(path).unwrap()
    }

    #[test]
    fn a_move_within_a_folder_relinks_its_listing_and_every_link() {
        let workspace = MemWorkspace::from_files(FILES);

        let outcome = move_concept(&workspace, "infra/time.md", "infra/clock.md", None).unwrap();

        assert_eq!(outcome.message, "moved /infra/time.md -> /infra/clock.md");
        assert_eq!(
            outcome.touched,
            [
                "infra/time.md",
                "infra/clock.md",
                "infra/index.md",
                "infra/ntp.md"
            ]
        );
        assert!(outcome.notes.is_empty());
        assert!(!workspace.is_file("infra/time.md"));
        assert_eq!(
            text(&workspace, "infra/clock.md"),
            "---\ntype: System\ntitle: Time\n---\nSee [NTP](/infra/ntp.md).\n"
        );
        assert_eq!(
            text(&workspace, "infra/index.md"),
            "# Infra\n\n# Concepts\n\n* [Time](clock.md) - the clock\n* [NTP](ntp.md) - sync\n"
        );
        assert_eq!(
            text(&workspace, "infra/ntp.md"),
            "---\ntype: System\ntitle: NTP\ndescription: How   hosts sync.\n---\n\
             Uses [time](/infra/clock.md#ports).\n"
        );
        let relink = ReplayOp::Relink {
            redirect: Redirect {
                from: "infra/time.md".to_string(),
                to: "infra/clock.md".to_string(),
                anchors: None,
            },
        };
        assert_eq!(
            outcome.replay,
            BTreeMap::from([("infra/index.md".to_string(), vec![relink])])
        );
    }

    #[test]
    fn a_move_to_a_name_with_a_space_writes_an_encoded_listing() {
        let workspace = MemWorkspace::from_files(FILES);

        move_concept(&workspace, "infra/time.md", "infra/wall clock.md", None).unwrap();

        assert_eq!(
            text(&workspace, "infra/index.md"),
            "# Infra\n\n# Concepts\n\n* [Time](wall%20clock.md) - the clock\n* [NTP](ntp.md) - sync\n"
        );
        assert_eq!(
            text(&workspace, "infra/ntp.md"),
            "---\ntype: System\ntitle: NTP\ndescription: How   hosts sync.\n---\n\
             Uses [time](/infra/wall%20clock.md#ports).\n"
        );
    }

    #[test]
    fn a_move_rewrites_angle_bracket_links_and_keeps_their_brackets() {
        let mut files: BTreeMap<&str, &str> = FILES.iter().copied().collect();
        files.insert("infra/ntp.md", "---\ntype: System\ntitle: NTP\n---\nSee [t](</infra/time.md#ports>) and [u](<time.md> \"title\").\n");
        files.insert(
            "infra/index.md",
            "# Infra\n\n# Concepts\n\n* [Time](<time.md>) - the clock\n",
        );
        let workspace = MemWorkspace::from_files(files);

        move_concept(&workspace, "infra/time.md", "infra/wall clock.md", None).unwrap();

        assert_eq!(
            text(&workspace, "infra/ntp.md"),
            "---\ntype: System\ntitle: NTP\n---\nSee [t](</infra/wall%20clock.md#ports>) and [u](<wall%20clock.md> \"title\").\n"
        );
        assert_eq!(
            text(&workspace, "infra/index.md"),
            "# Infra\n\n# Concepts\n\n* [Time](<wall%20clock.md>) - the clock\n"
        );
    }

    #[test]
    fn a_cross_folder_move_carries_an_angle_bracket_listing_with_its_brackets() {
        // `old_dir != new_dir`, so the listing goes through `relinked_bullet`.
        // The second case repeats `(time.md)` in the label, which must stay.
        for (listing, carried) in [
            (
                "* [Time](<time.md>) - the clock",
                "* [Time](<wall%20clock.md>) - the clock",
            ),
            (
                "* [Time (time.md)](<time.md#ports> \"t\") - the clock",
                "* [Time (time.md)](<wall%20clock.md#ports> \"t\") - the clock",
            ),
        ] {
            let mut files: BTreeMap<&str, String> =
                FILES.iter().map(|(p, t)| (*p, (*t).to_string())).collect();
            files.insert(
                "infra/index.md",
                format!("# Infra\n\n# Concepts\n\n{listing}\n"),
            );
            files.insert("other/index.md", "# Other\n\n# Concepts\n".to_string());
            let workspace =
                MemWorkspace::from_files(files.iter().map(|(path, text)| (*path, text.as_str())));

            move_concept(&workspace, "infra/time.md", "other/wall clock.md", None).unwrap();

            assert_eq!(
                text(&workspace, "infra/index.md"),
                "# Infra\n\n# Concepts\n\n"
            );
            assert_eq!(
                text(&workspace, "other/index.md"),
                format!("# Other\n\n# Concepts\n\n{carried}\n")
            );
        }
    }

    #[test]
    fn a_moved_name_with_unicode_whitespace_or_a_colon_still_resolves_everywhere() {
        // Within the folder and into a new one (which carries the listing);
        // every written destination must still parse as a link and resolve
        // to the moved file, not be read as text or as a URI scheme.
        for name in ["a\u{a0}b.md", "note:part.md", "x\u{2003}y:z.md"] {
            for new in [format!("infra/{name}"), format!("other/{name}")] {
                let workspace = MemWorkspace::from_files(FILES);

                move_concept(&workspace, "infra/time.md", &new, None).unwrap();

                let linked = |file: &str| {
                    let body = text(&workspace, file);
                    find_links(&body)
                        .iter()
                        .filter_map(|link| resolve_link(&workspace, &link.target, file))
                        .any(|resolved| resolved.path == new)
                };
                assert!(linked("infra/ntp.md"), "ntp.md for {new}");
                assert!(
                    linked(&join(dirname(&new), "index.md")),
                    "listing for {new}"
                );
            }
        }
    }

    #[test]
    fn a_move_to_a_new_folder_carries_its_listing() {
        let workspace = MemWorkspace::from_files(FILES);

        let outcome = move_concept(&workspace, "/infra/ntp", "ops/net/ntp.md", None).unwrap();

        assert_eq!(outcome.message, "moved /infra/ntp.md -> /ops/net/ntp.md");
        assert_eq!(
            outcome.touched,
            [
                "infra/ntp.md",
                "ops/net/ntp.md",
                "ops/net/index.md",
                "ops/index.md",
                "index.md",
                "infra/index.md",
                "infra/time.md"
            ]
        );
        assert_eq!(
            outcome.notes,
            [
                format!("created /ops/index.md{FOLDER_NOTE}"),
                format!("created /ops/net/index.md{FOLDER_NOTE}")
            ]
        );
        assert_eq!(
            text(&workspace, "infra/index.md"),
            "# Infra\n\n# Concepts\n\n* [Time](time.md) - the clock\n"
        );
        assert_eq!(
            text(&workspace, "ops/net/index.md"),
            "# Net\n\nTODO: say what this folder holds.\n\n# Concepts\n\n* [NTP](ntp.md) - sync\n"
        );
        // A relative link stays relative, through `relpath`.
        assert_eq!(
            text(&workspace, "infra/time.md"),
            "---\ntype: System\ntitle: Time\n---\nSee [NTP](../ops/net/ntp.md).\n"
        );
        assert_eq!(
            outcome.replay["infra/index.md"],
            [ReplayOp::Unlist {
                target: "infra/ntp.md".to_string(),
                bullet: Some("* [NTP](ntp.md) - sync".to_string()),
            }]
        );
        assert_eq!(
            outcome.replay["ops/net/index.md"],
            [
                ReplayOp::CreateIndex {
                    folder: "ops/net".to_string()
                },
                ReplayOp::ListBullet {
                    target: "ops/net/ntp.md".to_string(),
                    bullet: "* [NTP](ntp.md) - sync".to_string(),
                    section: None,
                    create_section: false,
                },
            ]
        );
        // The moved concept and the file whose link changed are free edits.
        assert!(!outcome.replay.contains_key("ops/net/ntp.md"));
        assert!(!outcome.replay.contains_key("infra/time.md"));
    }

    #[test]
    fn an_unlisted_concept_is_listed_from_its_frontmatter() {
        let workspace = MemWorkspace::from_files(FILES);

        let outcome =
            move_concept(&workspace, "infra/unlisted.md", "people/Unlisted.md", None).unwrap();

        assert_eq!(
            outcome.touched,
            ["infra/unlisted.md", "people/Unlisted.md", "people/index.md"]
        );
        assert_eq!(
            outcome.notes,
            ["note: Unlisted.md isn't short, lowercase and hyphenated"]
        );
        assert_eq!(
            text(&workspace, "people/index.md"),
            "# People\n\n# Concepts\n\n* [Unlisted](Unlisted.md) - Not listed.\n"
        );
        assert_eq!(text(&workspace, "infra/index.md"), INFRA_INDEX);
    }

    #[test]
    fn every_bookkeeping_edit_replays_onto_the_text_it_was_made_on() {
        let workspace = MemWorkspace::from_files(FILES);
        let original: BTreeMap<&str, &str> = FILES.into_iter().collect();

        let outcome = move_concept(&workspace, "infra/ntp.md", "ops/net/ntp.md", None).unwrap();

        assert_eq!(outcome.replay.len(), 4, "{:?}", outcome.replay.keys());
        for (path, ops) in &outcome.replay {
            // `copied`: the map holds `&str`s; `get` gives `Option<&&str>`.
            let before = original.get(path.as_str()).copied();
            let replayed = replay(path, before, ops).unwrap();
            assert_eq!(replayed, text(&workspace, path), "{path}");
        }
    }

    #[test]
    fn a_taken_reserved_or_missing_path_is_refused_before_anything_is_written() {
        let workspace = MemWorkspace::from_files(FILES);

        let taken = move_concept(&workspace, "infra/time.md", "infra/ntp.md", None).unwrap_err();
        let reserved =
            move_concept(&workspace, "infra/time.md", "infra/index.md", None).unwrap_err();
        let missing = move_concept(&workspace, "infra/none.md", "infra/x.md", None).unwrap_err();

        assert!(matches!(taken, OkfError::AlreadyExists { ref path } if path == "infra/ntp.md"));
        assert_eq!(
            reserved.to_string(),
            "infra/index.md: index.md is a reserved name, not a concept"
        );
        assert!(matches!(missing, OkfError::NotFound { .. }));
        assert_eq!(text(&workspace, "infra/index.md"), INFRA_INDEX);
        assert!(workspace.is_file("infra/time.md"));
    }

    #[test]
    fn a_directory_target_named_like_a_concept_is_invalid_path_not_already_exists() {
        let workspace =
            MemWorkspace::from_files(FILES.iter().copied().chain([("dir.md/c.md", "x\n")]));

        let error = move_concept(&workspace, "infra/time.md", "dir.md", None).unwrap_err();

        assert!(
            matches!(&error, OkfError::InvalidPath { reason, .. } if reason == "is a directory"),
            "{error:?}"
        );
        assert!(workspace.is_file("infra/time.md"));
    }

    #[test]
    fn a_target_below_a_file_is_refused_with_its_own_path() {
        let workspace = MemWorkspace::from_files(FILES);

        let below =
            move_concept(&workspace, "infra/time.md", "infra/ntp.md/x.md", None).unwrap_err();

        assert_eq!(
            below.to_string(),
            "infra/ntp.md/x.md: a parent component is a file"
        );
        assert_eq!(text(&workspace, "infra/index.md"), INFRA_INDEX);
        assert!(workspace.is_file("infra/time.md"));
    }

    #[test]
    fn an_unlisted_concept_with_bad_frontmatter_is_refused() {
        let mut files = FILES.to_vec();
        files.push(("infra/broken.md", "---\ntitle: [unclosed\n---\nBody.\n"));
        let workspace = MemWorkspace::from_files(files);

        let refused =
            move_concept(&workspace, "infra/broken.md", "people/broken.md", None).unwrap_err();

        assert!(
            matches!(refused, OkfError::FrontmatterParse { .. }),
            "{refused:?}"
        );
    }

    #[test]
    fn a_move_into_a_root_without_an_index_is_not_found() {
        let files = FILES.into_iter().filter(|(path, _)| *path != "index.md");
        let workspace = MemWorkspace::from_files(files);

        let refused = move_concept(&workspace, "infra/time.md", "time.md", None).unwrap_err();

        assert!(
            matches!(refused, OkfError::NotFound { ref path } if path == "index.md"),
            "{refused:?}"
        );
    }

    #[test]
    fn a_move_to_a_new_folder_describes_it_with_folder_summary() {
        let workspace = MemWorkspace::from_files(FILES);

        let outcome =
            move_concept(&workspace, "/infra/ntp", "ops/ntp.md", Some("Operations.")).unwrap();

        assert_eq!(
            text(&workspace, "index.md"),
            "# Root\n\n# Sections\n\n* [Infra](infra/) - systems\n* [Ops](ops/) - Operations.\n"
        );
        assert_eq!(
            outcome.replay["index.md"],
            [ReplayOp::ListBullet {
                target: "ops/index.md".to_string(),
                bullet: "* [Ops](ops/) - Operations.".to_string(),
                section: Some("Sections".to_string()),
                create_section: true,
            }]
        );
        assert!(outcome
            .notes
            .contains(&"created /ops/index.md; replace its TODO line".to_string()));
    }

    #[test]
    fn a_move_refuses_a_folder_summary_for_an_existing_folder_before_writing() {
        let workspace = MemWorkspace::from_files(FILES);

        let error = move_concept(&workspace, "/infra/ntp", "people/ntp.md", Some("x")).unwrap_err();

        assert!(
            matches!(&error, OkfError::Refused { reason } if reason.contains("/people/ exists")),
            "{error:?}"
        );
        assert!(workspace.is_file("infra/ntp.md"));
        assert_eq!(text(&workspace, "infra/index.md"), INFRA_INDEX);
    }

    #[test]
    fn a_move_leaves_a_fenced_example_bullet_and_carries_the_real_one() {
        let mut files: BTreeMap<&str, String> =
            FILES.iter().map(|(p, t)| (*p, (*t).to_string())).collect();
        for (fence, name) in [("```", "backtick"), ("~~~", "tilde")] {
            let example = format!("{fence}\n* [Time](time.md) - example\n{fence}\n");
            files.insert(
                "infra/index.md",
                format!("# Infra\n\n{example}\n# Concepts\n\n* [Time](time.md) - real\n"),
            );
            files.insert("other/index.md", "# Other\n\n# Concepts\n".to_string());
            let workspace =
                MemWorkspace::from_files(files.iter().map(|(path, text)| (*path, text.as_str())));

            move_concept(&workspace, "infra/time.md", "other/clock.md", None).unwrap();

            assert_eq!(
                text(&workspace, "infra/index.md"),
                format!("# Infra\n\n{example}\n# Concepts\n\n"),
                "{name}"
            );
            assert_eq!(
                text(&workspace, "other/index.md"),
                "# Other\n\n# Concepts\n\n* [Time](clock.md) - real\n",
                "{name}"
            );
        }
    }

    #[test]
    fn a_carried_listing_keeps_a_link_inside_a_code_span_that_closes_on_a_later_line() {
        // On its own the first line opens no code span, so a bullet-only scan
        // would rewrite the second link, which the whole index reads as code.
        let mut files: BTreeMap<&str, String> =
            FILES.iter().map(|(p, t)| (*p, (*t).to_string())).collect();
        files.insert(
            "infra/index.md",
            "# Infra\n\n# Concepts\n\n* [Time](time.md) - `see [Time](time.md)\n  more`\n"
                .to_string(),
        );
        files.insert("other/index.md", "# Other\n\n# Concepts\n".to_string());
        let workspace =
            MemWorkspace::from_files(files.iter().map(|(path, text)| (*path, text.as_str())));

        move_concept(&workspace, "infra/time.md", "other/clock.md", None).unwrap();

        assert_eq!(
            text(&workspace, "other/index.md"),
            "# Other\n\n# Concepts\n\n* [Time](clock.md) - `see [Time](time.md)\n"
        );
    }

    /// A ready catalog with `infra/time.md` owning `time.files/pic.png` (a
    /// manifest stand-in) and `other.md`, linked from `hub.md`, `index.md`
    /// and `log.md`.
    fn with_attachment() -> MemWorkspace {
        MemWorkspace::from_files([
            ("index.md", "# Root\n\n* [Infra](infra/) - systems\n"),
            (
                "infra/index.md",
                "# Infra\n\n# Concepts\n\n* [Time](time.md) - the clock\n",
            ),
            (
                "infra/time.md",
                "---\ntype: System\ntitle: Time\n---\nSee [pic](time.files/pic.png).\n",
            ),
            ("infra/time.files/pic.png", "{\"manifest\": 1}"),
            ("other.md", "---\ntype: Note\ntitle: O\n---\nOther.\n"),
            (
                "hub.md",
                "---\ntype: Note\ntitle: Hub\n---\n[a](/infra/time.files/pic.png) \
                 [b](infra/time.files/pic.png#x)\n",
            ),
            (
                "log.md",
                "# Log\n\n## 2026-12-01\n\n* **Update:** [p](/infra/time.files/pic.png).\n",
            ),
        ])
        .with_attachments_ready(true)
    }

    #[test]
    fn moving_a_concept_relinks_links_into_its_attachments_in_one_pass() {
        let workspace = with_attachment();

        let outcome = move_concept(&workspace, "infra/time.md", "infra/clock.md", None).unwrap();

        assert_eq!(
            text(&workspace, "infra/clock.md"),
            "---\ntype: System\ntitle: Time\n---\nSee [pic](/infra/clock.files/pic.png).\n"
        );
        assert_eq!(
            text(&workspace, "hub.md"),
            "---\ntype: Note\ntitle: Hub\n---\n[a](/infra/clock.files/pic.png) \
             [b](infra/clock.files/pic.png#x)\n"
        );
        assert_eq!(
            workspace
                .read_to_string("infra/clock.files/pic.png")
                .unwrap(),
            "{\"manifest\": 1}"
        );
        assert!(!workspace.is_file("infra/time.files/pic.png"));
        // The log's edit is replayable, one `Relink` per redirect that changed it.
        let relinks: Vec<_> = outcome.replay["log.md"]
            .iter()
            .map(|op| match op {
                ReplayOp::Relink { redirect } => redirect.from.as_str(),
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(relinks, ["infra/time.files/pic.png"]);
        assert_eq!(
            outcome.attachment_authority,
            AttachmentAuthority::Attachment
        );
    }

    #[test]
    fn move_attachment_moves_the_manifest_and_relinks() {
        let workspace = with_attachment();

        let outcome = move_attachment(
            &workspace,
            "/infra/time.files/pic.png",
            "/other",
            Some("moved.png"),
        )
        .unwrap();

        assert_eq!(
            outcome.message,
            "moved /infra/time.files/pic.png -> /other.files/moved.png"
        );
        assert_eq!(
            workspace.read_to_string("other.files/moved.png").unwrap(),
            "{\"manifest\": 1}"
        );
        assert!(!workspace.is_file("infra/time.files/pic.png"));
        assert_eq!(
            outcome.attachment_authority,
            AttachmentAuthority::Attachment
        );
        assert!(text(&workspace, "hub.md").contains("[a](/other.files/moved.png)"));
        assert!(text(&workspace, "infra/time.md").contains("[pic](../other.files/moved.png)"));
        assert!(matches!(
            outcome.replay["log.md"].as_slice(),
            [ReplayOp::Relink { redirect }] if redirect.to == "other.files/moved.png"
        ));
    }

    #[test]
    fn move_attachment_refuses_before_it_writes() {
        let ready = with_attachment;
        let refuse = |from: &str, to: &str, name: Option<&str>| {
            let workspace = ready();
            let error = move_attachment(&workspace, from, to, name).unwrap_err();
            // Nothing changed: every file reads as it did.
            for (path, content) in with_attachment_files() {
                assert_eq!(workspace.read_to_string(&path).unwrap(), content, "{path}");
            }
            error
        };

        assert_eq!(refuse("infra/time.md", "other", None).kind(), "InvalidPath");
        assert_eq!(
            refuse("infra/time.files/none.png", "other", None).kind(),
            "NotFound"
        );
        assert_eq!(
            refuse("infra/time.files/pic.png", "missing", None).kind(),
            "NotFound"
        );
        assert_eq!(
            refuse("infra/time.files/pic.png", "infra/time.files/pic.png", None).kind(),
            "InvalidPath"
        );
        // Onto itself.
        assert_eq!(
            refuse("infra/time.files/pic.png", "infra/time", None).kind(),
            "Refused"
        );
        assert_eq!(
            refuse("infra/time.files/pic.png", "other", Some("a/b")).kind(),
            "InvalidPath"
        );
        // A catalog that is not ready.
        let not_ready = MemWorkspace::from_files([("a.md", "x"), ("a.files/p.png", "{}")]);
        assert_eq!(
            move_attachment(&not_ready, "a.files/p.png", "a", Some("q.png"))
                .unwrap_err()
                .kind(),
            "Refused"
        );
    }

    #[test]
    fn move_attachment_never_replaces_a_file() {
        let workspace = with_attachment();
        workspace
            .write_atomic("other.files/pic.png", "{\"manifest\": 2}")
            .unwrap();

        let error =
            move_attachment(&workspace, "infra/time.files/pic.png", "other", None).unwrap_err();

        assert_eq!(error.kind(), "Refused", "{error}");
        assert_eq!(
            workspace.read_to_string("other.files/pic.png").unwrap(),
            "{\"manifest\": 2}"
        );
        assert!(workspace.is_file("infra/time.files/pic.png"));
    }

    /// The files [`with_attachment`] starts with, as `(path, text)`.
    fn with_attachment_files() -> Vec<(String, String)> {
        let workspace = with_attachment();
        workspace
            .files_under("infra/time.files")
            .into_iter()
            .chain(["hub.md", "log.md", "infra/time.md", "other.md"].map(String::from))
            .map(|path| {
                let content = workspace.read_to_string(&path).unwrap();
                (path, content)
            })
            .collect()
    }
}
