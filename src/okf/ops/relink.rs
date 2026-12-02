//! Link rewriting across a catalog: `okf.py`'s `rewrite_links` (`:1343`).
//! `okf.py`'s `mv` and `split` use it to point every link into a moved
//! document (or a moved section) at its new place; M6 ports both onto it.
//! Publish replays its link rewrites in `index.md` and `log.md` through
//! [`crate::okf::ops::ReplayOp::Relink`].
//!
//! A link keeps its style: in-page (`#x`), bundle-absolute (`/dir/x.md`) or
//! relative (`x.md`). A document that has just been moved, or created from
//! another's text, gets bundle-absolute links, the catalog's preferred style.
//!
//! Files are read byte for byte (`okf.py` opens them with `newline=""`) and
//! split on `\n` only, so a `\r\n` file keeps its line endings: only link
//! targets change. `rewrite_text` (crate-internal) is one file's rewrite,
//! pure over its text, so a replay can share it with [`rewrite_links`].
//!
//! `delete_concept` uses the same link resolution to unlink a deleted
//! concept from `log.md` files (issue #658): `unlink_text` (crate-internal)
//! turns each link into it into its link text, and `into_links_to` is the one
//! test of "a link into a document" that the edit and the delete's
//! `StillLinked` check share. Publish replays it through
//! [`crate::okf::ops::ReplayOp::Unlink`].

use std::borrow::Cow;
use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::error::OkfError;
use crate::okf::markdown::{encode_link_path, link_lines, resolve_link, LinkMatch};
use crate::okf::paths::{dirname, is_concept, outside_link_graph, relpath};
use crate::okf::pystr::py_unquote;
use crate::okf::workspace::Workspace;

/// Which links a rewrite redirects, and where: `rewrite_links`' `fn`, as
/// data, so a replay op can store it (a record, so its fields are public).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Redirect {
    /// The catalog-relative path whose links are redirected.
    pub from: String,
    /// Where they point afterwards.
    pub to: String,
    /// `None`: every link into `from`, its fragment kept (`mv`). `Some`:
    /// only links into `from` whose fragment, percent-decoded and
    /// lower-cased, is a key; the value is the new fragment, `None` to drop
    /// it (`split`'s `amap`).
    pub anchors: Option<BTreeMap<String, Option<String>>>,
}

impl Redirect {
    /// Where a link into `target` with `fragment` points now (`okf.py`'s
    /// `fn(t, frag)`).
    ///
    /// # Arguments
    /// * `target` - the link's resolved, catalog-relative target.
    /// * `fragment` - the text after its first `#`, if it has one.
    ///
    /// # Returns
    /// The new target and fragment, or `None` to leave the link alone.
    #[tracing::instrument(level = "debug", skip_all)]
    pub fn apply(&self, target: &str, fragment: Option<&str>) -> Option<(String, Option<String>)> {
        if target != self.from {
            return None;
        }
        match &self.anchors {
            None => Some((self.to.clone(), fragment.map(str::to_string))),
            Some(anchors) => {
                // `?` on an `Option`: a link without a fragment is left alone.
                // `norm_fragment`: `unquote(frag).lower()`.
                let wanted = py_unquote(fragment?).to_lowercase();
                anchors
                    .get(&wanted)
                    .map(|new_fragment| (self.to.clone(), new_fragment.clone()))
            }
        }
    }
}

/// A document whose relative and in-page links were written somewhere
/// else: a file just moved, or created from another file's text
/// (`rewrite_links`' `moved`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Moved<'a> {
    /// Where the document is now.
    pub path: &'a str,
    /// The path its links were written against.
    pub written_at: &'a str,
}

/// Port of `rewrite_links`: rewrites the links `redirect` names in every
/// markdown file of the catalog, and writes the files that changed.
///
/// # Arguments
/// * `workspace` - the catalog, after the move or split wrote its files.
/// * `redirect` - which links to redirect, and where.
/// * `moved` - the one document whose links were written at another path.
///
/// # Returns
/// The files changed, in walk order (`os.walk`'s, as `okf.py` lists them).
///
/// # Errors
/// The workspace's read or write error (a markdown file that is not UTF-8
/// is [`OkfError::Io`], where `okf.py` raises `UnicodeDecodeError`).
#[tracing::instrument(level = "debug", skip_all)]
pub fn rewrite_links(
    workspace: &dyn Workspace,
    redirect: &Redirect,
    moved: Option<Moved<'_>>,
) -> Result<Vec<String>, OkfError> {
    // `slice::from_ref` views one value as a one-item slice, without a copy.
    let changed = rewrite_links_many(workspace, std::slice::from_ref(redirect), moved)?;
    Ok(changed.into_iter().map(|(path, _)| path).collect())
}

/// [`rewrite_links`] for several redirects at once (a concept moved together
/// with its attachments, plan Task 11): each markdown file is read once, gets
/// every redirect in turn and is written once. The result is what running
/// [`rewrite_links`] once per redirect, in order, would leave.
///
/// # Arguments
/// * `workspace` - the catalog, after the move wrote its files.
/// * `redirects` - which links to redirect, and where, applied in order.
/// * `moved` - the one document whose links were written at another path.
///
/// # Returns
/// Each file changed, in walk order, with the redirects that changed it (in
/// the order they were applied), so the caller can record a replay op for each.
///
/// # Errors
/// As [`rewrite_links`].
#[tracing::instrument(level = "debug", skip_all)]
pub fn rewrite_links_many<'r>(
    workspace: &dyn Workspace,
    redirects: &'r [Redirect],
    moved: Option<Moved<'_>>,
) -> Result<Vec<(String, Vec<&'r Redirect>)>, OkfError> {
    let mut changed = Vec::new();
    for path in workspace.list_markdown()? {
        if outside_link_graph(&path) {
            continue;
        }
        let base = match moved {
            Some(moved) if moved.path == path => moved.written_at,
            Some(_) | None => path.as_str(),
        };
        // Byte for byte: `rewrite_text` splits on `\n` and leaves `\r` alone.
        let original = workspace.read_to_string(&path)?;
        // One pass applies every redirect, so each link is resolved against
        // `base` exactly once: a link an earlier redirect left alone (a
        // `#fragment` that names the moved document itself) is never read
        // again as the old path. The same pass says which redirects matched.
        let mut matched = vec![false; redirects.len()];
        if let Some(text) =
            rewrite_text_many(workspace, &path, base, &original, redirects, &mut matched)
        {
            workspace.write_atomic(&path, &text)?;
            let applied = redirects
                .iter()
                .zip(&matched)
                .filter_map(|(redirect, hit)| hit.then_some(redirect))
                .collect();
            changed.push((path, applied));
        }
    }
    Ok(changed)
}

/// One file's rewrite: `rewrite_links`' loop body.
///
/// # Arguments
/// * `workspace` - resolves links. A directory link written without a
///   trailing slash (`[x](../a)`) reaches its `index.md` only through
///   [`Workspace::is_dir`]. The replay passes an empty workspace, which is
///   enough only while `redirect.from` is a concept (not an `index.md`): no
///   directory link can point at a concept. `move_concept` and
///   `split_concept` only ever redirect a concept, and the replay
///   refuses any other source with an error. [`rewrite_links`] has the real workspace, so it
///   also handles an `index.md` source, as `okf.py` does.
/// * `path` - the file's catalog-relative path.
/// * `base` - the path its links were written against (`path`, unless it
///   was just moved).
/// * `text` - its content, as stored.
/// * `redirect` - which links to redirect.
///
/// # Returns
/// The new text, or `None` when no line changed.
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) fn rewrite_text(
    workspace: &dyn Workspace,
    path: &str,
    base: &str,
    text: &str,
    redirect: &Redirect,
) -> Option<String> {
    rewrite_text_many(
        workspace,
        path,
        base,
        text,
        std::slice::from_ref(redirect),
        &mut [false],
    )
}

/// [`rewrite_text`] for several redirects applied to each link in turn, the
/// link resolved once against `base`. `matched[i]` is set when `redirects[i]`
/// redirected a link that was rewritten (`matched` is as long as `redirects`).
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) fn rewrite_text_many(
    workspace: &dyn Workspace,
    path: &str,
    base: &str,
    text: &str,
    redirects: &[Redirect],
    matched: &mut [bool],
) -> Option<String> {
    let mut changed = false;
    // `Cow` keeps every unchanged line borrowed; only rewritten lines are new strings.
    let lines: Vec<Cow<'_, str>> = link_lines(text)
        .map(|(line, links)| {
            match rewrite_line(
                workspace,
                path,
                base,
                (line, &links),
                (redirects, &mut *matched),
            ) {
                Some(updated) if updated != line => {
                    changed = true;
                    Cow::Owned(updated)
                }
                Some(_) | None => Cow::Borrowed(line),
            }
        })
        .collect();
    changed.then(|| lines.join("\n"))
}

/// `LINK_RE.sub(repl, line)`: the line with each redirected link's target
/// replaced, or `None` if no link was redirected.
#[tracing::instrument(level = "trace", skip_all)]
fn rewrite_line(
    workspace: &dyn Workspace,
    path: &str,
    base: &str,
    (line, links): (&str, &[LinkMatch]),
    (redirects, matched): (&[Redirect], &mut [bool]),
) -> Option<String> {
    let mut out: Option<String> = None;
    let mut copied = 0;
    for link in links {
        let Some(target) = redirected_target(
            workspace,
            path,
            base,
            &link.target,
            (redirects, &mut *matched),
        ) else {
            continue;
        };
        // `get_or_insert_with` builds the output only once a link changes.
        let buffer = out.get_or_insert_with(|| String::with_capacity(line.len() + 16));
        buffer.push_str(&line[copied..link.target_range.start]);
        buffer.push_str(&target);
        copied = link.target_range.end;
    }
    // `map` runs only when something was rewritten; `mut` lets the closure
    // append the rest of the line to the buffer it now owns.
    out.map(|mut buffer| {
        buffer.push_str(&line[copied..]);
        buffer
    })
}

/// `rewrite_links`' `repl`: the new target text of one link, or `None` to
/// keep the link as written.
#[tracing::instrument(level = "trace", skip_all)]
fn redirected_target(
    workspace: &dyn Workspace,
    path: &str,
    base: &str,
    raw: &str,
    (redirects, matched): (&[Redirect], &mut [bool]),
) -> Option<String> {
    // `raw.partition("#")`: the part before the first `#`, and the fragment
    // (`None` when there is no `#` at all, `Some("")` for a bare `#`).
    let (target_part, fragment) = match raw.split_once('#') {
        Some((target, fragment)) => (target, Some(fragment)),
        None => (raw, None),
    };
    let own = raw.starts_with('#');
    let (target, absolute) = if own {
        (base.to_string(), true)
    } else {
        // External and empty targets are left alone (`tgt is None`).
        let resolved = resolve_link(workspace, raw, base)?;
        (resolved.path, resolved.absolute)
    };
    // Each redirect sees the previous one's result; their `from` paths differ,
    // so at most one matches a given link in practice.
    let mut hits = Vec::new();
    let (new_target, new_fragment) = redirects.iter().enumerate().fold(
        (target.clone(), fragment.map(str::to_string)),
        |(target, fragment), (index, redirect)| match redirect.apply(&target, fragment.as_deref()) {
            Some(next) => {
                hits.push(index);
                next
            }
            None => (target, fragment),
        },
    );
    let unchanged = new_target == target && new_fragment.as_deref() == fragment;
    if unchanged && (base == path || absolute) && (!own || new_target == path) {
        return None;
    }
    // The link is rewritten: the redirects that matched it are attributed.
    for index in hits {
        matched[index] = true;
    }
    // A fragment that is empty counts as none, as Python's `if nfrag`.
    let fragment = new_fragment
        .as_deref()
        .filter(|fragment| !fragment.is_empty());
    let mut new = if own && new_target == path {
        match fragment {
            Some(fragment) => format!("#{fragment}"),
            None => format!("/{}", encode_link_path(&new_target)),
        }
    } else if own || absolute || (base != path && is_concept(path)) {
        // `strip_suffix` gives `Some(folder/)` only when the path ends in `index.md`.
        match new_target.strip_suffix("index.md") {
            Some(folder) if target_part.ends_with('/') && new_target.ends_with("/index.md") => {
                format!("/{}", encode_link_path(folder))
            }
            Some(_) | None => format!("/{}", encode_link_path(&new_target)),
        }
    } else if target_part.ends_with('/') && new_target.ends_with("index.md") {
        // `dirname(ntgt) or "."`: `relpath` reads `""` as the root.
        let folder = relpath(dirname(&new_target), dirname(path));
        format!("{}/", encode_link_path(&folder))
    } else {
        encode_link_path(&relpath(&new_target, dirname(path))).into_owned()
    };
    if let Some(fragment) = fragment {
        if !new.starts_with('#') {
            new.push('#');
            new.push_str(fragment);
        }
    }
    Some(new)
}

/// The links of `links` that resolve to `target`, as `delete_concept`'s guard and [`unlink_text`] read them.
#[tracing::instrument(level = "trace", skip_all)]
pub(crate) fn into_links_to(
    workspace: &dyn Workspace,
    links: Vec<LinkMatch>,
    source: &str,
    target: &str,
) -> Vec<LinkMatch> {
    links
        .into_iter()
        .filter(|link| {
            resolve_link(workspace, &link.target, source)
                .is_some_and(|resolved| resolved.path == target)
        })
        .collect()
}

/// `delete_concept`'s edit of a `log.md`: every link into `target` becomes
/// its link text (`[X](/infra/x.md "title")` becomes `X`), so the entry
/// keeps its words and nothing is left pointing at the deleted concept.
/// Every other byte is kept, `\r\n` endings included, as [`rewrite_text`]
/// keeps them, so the op and its replay produce the same text.
///
/// # Arguments
/// * `workspace` - resolves links, as for [`rewrite_text`].
/// * `path` - the file's catalog-relative path.
/// * `text` - its content, as stored.
/// * `target` - the deleted concept's catalog-relative path.
///
/// # Returns
/// The new text, or `None` when no link resolves to `target`. The text is
/// reparsed whole after each pass, so code spans and blocks stay protected
/// as the text shrinks. A second pass is needed only when a link's text and
/// what follows it form a new link (`[[a](x.md)](x.md)` leaves `[a](x.md)`);
/// each pass shortens the text, so it ends, and the result has no link into
/// `target`, which keeps the replay idempotent.
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) fn unlink_text(
    workspace: &dyn Workspace,
    path: &str,
    text: &str,
    target: &str,
) -> Option<String> {
    let mut current: Option<String> = None;
    loop {
        let text = current.as_deref().unwrap_or(text);
        let mut changed = false;
        let mut lines: Vec<Cow<'_, str>> = Vec::new();
        for (line, found) in link_lines(text) {
            let links = into_links_to(workspace, found, path, target);
            if links.is_empty() {
                lines.push(Cow::Borrowed(line));
                continue;
            }
            changed = true;
            let mut out = String::with_capacity(line.len());
            let mut copied = 0;
            for link in &links {
                out.push_str(&line[copied..link.range.start]);
                out.push_str(&link.text);
                copied = link.range.end;
            }
            out.push_str(&line[copied..]);
            lines.push(Cow::Owned(out));
        }
        if !changed {
            return current;
        }
        current = Some(lines.join("\n"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::okf::workspace::MemWorkspace;

    /// A catalog just after `moves/alpha.md` became `moves/renamed.md`.
    const MOVE_FILES: [(&str, &str); 8] = [
        ("index.md", "# Root\n\n* [Moves](moves/) - m\n"),
        ("AGENTS.md", "See [alpha](moves/alpha.md).\n"),
        (
            "log.md",
            "# Log\n\n## 2026-11-03\n\n* **Update:** Added [alpha](/moves/alpha.md).\n",
        ),
        ("moves/index.md", "# Moves\n\n* [Alpha](alpha.md) - first\n"),
        (
            "moves/renamed.md",
            "---\ntype: Note\n---\nSee [beta](beta.md), [part](#part) and \
             [web](https://example.com/x).\n\n## Part\n",
        ),
        (
            "moves/beta.md",
            "---\ntype: Note\n---\nBack to [alpha](alpha.md#part) and \
             [abs](/moves/alpha.md).\r\nUntouched line.\r\n",
        ),
        (
            "people/linker.md",
            "---\ntype: Note\n---\nSee [alpha](../moves/alpha.md#Part) and [folder](/moves/).\n",
        ),
        ("people/other.md", "---\ntype: Note\n---\nNo links here.\n"),
    ];

    fn redirect(from: &str, to: &str) -> Redirect {
        Redirect {
            from: from.to_string(),
            to: to.to_string(),
            anchors: None,
        }
    }

    fn text(workspace: &MemWorkspace, path: &str) -> String {
        workspace.read_to_string(path).unwrap()
    }

    #[test]
    fn a_move_redirects_every_style_and_keeps_fragments_and_line_endings() {
        let workspace = MemWorkspace::from_files(MOVE_FILES);
        let moved = Moved {
            path: "moves/renamed.md",
            written_at: "moves/alpha.md",
        };

        let changed = rewrite_links(
            &workspace,
            &redirect("moves/alpha.md", "moves/renamed.md"),
            Some(moved),
        )
        .unwrap();

        assert_eq!(
            changed,
            [
                "log.md",
                "moves/beta.md",
                "moves/index.md",
                "moves/renamed.md",
                "people/linker.md"
            ]
        );
        assert_eq!(
            text(&workspace, "log.md"),
            "# Log\n\n## 2026-11-03\n\n* **Update:** Added [alpha](/moves/renamed.md).\n"
        );
        // Relative stays relative, absolute stays absolute, `\r\n` stays.
        assert_eq!(
            text(&workspace, "moves/beta.md"),
            "---\ntype: Note\n---\nBack to [alpha](renamed.md#part) and \
             [abs](/moves/renamed.md).\r\nUntouched line.\r\n"
        );
        assert_eq!(
            text(&workspace, "moves/index.md"),
            "# Moves\n\n* [Alpha](renamed.md) - first\n"
        );
        // The moved file's relative links become absolute; in-page ones stay.
        assert_eq!(
            text(&workspace, "moves/renamed.md"),
            "---\ntype: Note\n---\nSee [beta](/moves/beta.md), [part](#part) and \
             [web](https://example.com/x).\n\n## Part\n"
        );
        // The fragment is kept as written (`#Part`), and the folder link is not this file's.
        assert_eq!(
            text(&workspace, "people/linker.md"),
            "---\ntype: Note\n---\nSee [alpha](../moves/renamed.md#Part) and [folder](/moves/).\n"
        );
        // The root AGENTS.md is not catalog content.
        assert_eq!(
            text(&workspace, "AGENTS.md"),
            "See [alpha](moves/alpha.md).\n"
        );
    }

    #[test]
    fn a_rewritten_destination_is_percent_encoded_and_still_resolves() {
        let workspace = MemWorkspace::from_files([
            ("moves/alpha.md", "# Alpha\n"),
            (
                "moves/beta.md",
                "[rel](alpha.md#Part) [abs](/moves/alpha.md) [enc](a%20b.md)\n",
            ),
            ("moves/a b.md", "# Spaced\n"),
        ]);
        let moved = Moved {
            path: "moves/100% (new).md",
            written_at: "moves/alpha.md",
        };

        rewrite_links(
            &workspace,
            &redirect("moves/alpha.md", "moves/100% (new).md"),
            Some(moved),
        )
        .unwrap();

        // The new name is encoded, the fragment is kept, and the encoded
        // link to another file is left as written.
        assert_eq!(
            text(&workspace, "moves/beta.md"),
            "[rel](100%25%20%28new%29.md#Part) [abs](/moves/100%25%20%28new%29.md) [enc](a%20b.md)\n"
        );
        // The encoded destination resolves to the moved file.
        let resolved = resolve_link(&workspace, "100%25%20%28new%29.md", "moves/beta.md");
        assert_eq!(resolved.unwrap().path, "moves/100% (new).md");
    }

    #[test]
    fn an_encoded_link_to_the_moved_file_is_redirected() {
        let workspace = MemWorkspace::from_files([
            ("moves/a b.md", "# Spaced\n"),
            ("moves/beta.md", "[x](a%20b.md)\n"),
        ]);

        rewrite_links(&workspace, &redirect("moves/a b.md", "moves/c.md"), None).unwrap();

        assert_eq!(text(&workspace, "moves/beta.md"), "[x](c.md)\n");
    }

    #[test]
    fn an_angle_bracket_link_to_the_moved_file_is_redirected_and_keeps_its_brackets() {
        let workspace = MemWorkspace::from_files([
            ("moves/a b.md", "# Spaced\n"),
            (
                "moves/beta.md",
                "[x](<a b.md#h> \"t\") [y](</moves/a b.md>)\n",
            ),
        ]);

        rewrite_links(&workspace, &redirect("moves/a b.md", "moves/c d.md"), None).unwrap();

        assert_eq!(
            text(&workspace, "moves/beta.md"),
            "[x](<c%20d.md#h> \"t\") [y](</moves/c%20d.md>)\n"
        );
    }

    #[test]
    fn a_split_redirect_moves_only_the_named_anchors() {
        let workspace = MemWorkspace::from_files([
            (
                "splits/parent.md",
                "---\ntype: Note\n---\n# Intro\n\nSee [bg](#background).\n\n## Background\n",
            ),
            (
                "splits/background.md",
                "---\ntype: Note\n---\nIntro [back](#intro) and [detail](#detail).\n\n# Detail\n",
            ),
            (
                "splits/user.md",
                "---\ntype: Note\n---\n[a](/splits/parent.md#background) [b](parent.md#Detail) \
                 [c](/splits/parent.md#intro) [d](/splits/parent.md)\n",
            ),
        ]);
        let anchors = BTreeMap::from([
            ("background".to_string(), None),
            ("detail".to_string(), Some("detail".to_string())),
        ]);
        let redirect = Redirect {
            from: "splits/parent.md".to_string(),
            to: "splits/background.md".to_string(),
            anchors: Some(anchors),
        };
        let moved = Moved {
            path: "splits/background.md",
            written_at: "splits/parent.md",
        };

        let changed = rewrite_links(&workspace, &redirect, Some(moved)).unwrap();

        assert_eq!(
            changed,
            ["splits/background.md", "splits/parent.md", "splits/user.md"]
        );
        assert_eq!(
            text(&workspace, "splits/background.md"),
            "---\ntype: Note\n---\nIntro [back](/splits/parent.md#intro) and \
             [detail](#detail).\n\n# Detail\n"
        );
        assert_eq!(
            text(&workspace, "splits/parent.md"),
            "---\ntype: Note\n---\n# Intro\n\nSee [bg](/splits/background.md).\n\n## Background\n"
        );
        assert_eq!(
            text(&workspace, "splits/user.md"),
            "---\ntype: Note\n---\n[a](/splits/background.md) [b](background.md#detail) \
             [c](/splits/parent.md#intro) [d](/splits/parent.md)\n"
        );
    }

    #[test]
    fn folder_links_keep_their_trailing_slash() {
        let workspace = MemWorkspace::from_files([
            ("a/index.md", "# A\n"),
            ("b/index.md", "# B\n"),
            (
                "c/x.md",
                "---\ntype: Note\n---\n[rel](../a/) [abs](/a/) [file](../a/index.md#top) \
                 [root](../index.md)\n",
            ),
            ("index.md", "# Root\n"),
        ]);

        let changed =
            rewrite_links(&workspace, &redirect("a/index.md", "b/index.md"), None).unwrap();

        assert_eq!(changed, ["c/x.md"]);
        assert_eq!(
            text(&workspace, "c/x.md"),
            "---\ntype: Note\n---\n[rel](../b/) [abs](/b/) [file](../b/index.md#top) \
             [root](../index.md)\n"
        );
    }

    #[test]
    fn relink_leaves_code_spans_and_blocks_untouched() {
        let workspace = MemWorkspace::from_files(MOVE_FILES);
        let text = "[a](alpha.md) `[a](alpha.md)` [b](alpha.md)\n\
                    ```\n[a](alpha.md)\n```\n    [a](alpha.md)\n";
        let redirect = redirect("moves/alpha.md", "moves/renamed.md");

        let rewritten = rewrite_text(
            &workspace,
            "moves/beta.md",
            "moves/beta.md",
            text,
            &redirect,
        )
        .expect("the plain links are rewritten");

        assert_eq!(
            rewritten,
            "[a](renamed.md) `[a](alpha.md)` [b](renamed.md)\n\
             ```\n[a](alpha.md)\n```\n    [a](alpha.md)\n"
        );
    }

    #[test]
    fn unlink_leaves_code_spans_and_blocks_untouched() {
        let workspace = MemWorkspace::from_files(MOVE_FILES);
        let text = "[a](alpha.md) `[a](alpha.md)`\n```\n[a](alpha.md)\n```\n";

        let unlinked = unlink_text(&workspace, "moves/beta.md", text, "moves/alpha.md")
            .expect("the plain link is unlinked");

        assert_eq!(unlinked, "a `[a](alpha.md)`\n```\n[a](alpha.md)\n```\n");
        // A span over a line break stays code on the later passes too.
        assert_eq!(
            unlink_text(
                &workspace,
                "moves/beta.md",
                "`start\n[a](alpha.md)` [b](alpha.md)",
                "moves/alpha.md"
            )
            .as_deref(),
            Some("`start\n[a](alpha.md)` b")
        );
        // A nested link surfaces on the second pass and is unlinked there.
        assert_eq!(
            unlink_text(
                &workspace,
                "moves/beta.md",
                "[[a](alpha.md)](alpha.md)",
                "moves/alpha.md"
            )
            .as_deref(),
            Some("a")
        );
        assert!(unlink_text(
            &workspace,
            "moves/beta.md",
            "`[a](alpha.md)`",
            "moves/alpha.md"
        )
        .is_none());
    }

    #[test]
    fn rewrite_text_is_none_when_nothing_points_at_the_source() {
        let workspace = MemWorkspace::default();
        let text = "Plain [web](https://example.com/a.md) and [other](b.md) and [x](#x).\n";

        let result = rewrite_text(&workspace, "a.md", "a.md", text, &redirect("c.md", "d.md"));

        assert_eq!(result, None);
    }

    #[test]
    fn redirect_matches_anchors_after_decoding_and_lower_casing() {
        let anchors = BTreeMap::from([("open items".to_string(), Some("todo".to_string()))]);
        let redirect = Redirect {
            from: "a.md".to_string(),
            to: "b.md".to_string(),
            anchors: Some(anchors),
        };

        let decoded = redirect.apply("a.md", Some("Open%20Items"));
        let unnamed = redirect.apply("a.md", Some("other"));
        let bare = redirect.apply("a.md", None);
        let elsewhere = redirect.apply("z.md", Some("open items"));

        assert_eq!(
            decoded,
            Some(("b.md".to_string(), Some("todo".to_string())))
        );
        assert_eq!((unnamed, bare, elsewhere), (None, None, None));
    }

    #[test]
    fn rewrite_links_many_equals_the_redirects_applied_one_after_another() {
        let files = [
            (
                "a.md",
                "[x](/old.md) [y](/old.files/p.png) [z](old.files/p.png#h)\n",
            ),
            ("b.md", "[x](/old.md#top)\n"),
            ("c.md", "nothing\n"),
        ];
        let redirects = [
            Redirect {
                from: "old.md".into(),
                to: "new.md".into(),
                anchors: None,
            },
            Redirect {
                from: "old.files/p.png".into(),
                to: "new.files/p.png".into(),
                anchors: None,
            },
        ];
        let together = MemWorkspace::from_files(files);
        let one_by_one = MemWorkspace::from_files(files);

        let changed = rewrite_links_many(&together, &redirects, None).unwrap();
        for redirect in &redirects {
            rewrite_links(&one_by_one, redirect, None).unwrap();
        }

        for (path, _) in files {
            assert_eq!(
                together.read_to_string(path).unwrap(),
                one_by_one.read_to_string(path).unwrap(),
                "{path}"
            );
        }
        let names: Vec<_> = changed.iter().map(|(path, _)| path.as_str()).collect();
        assert_eq!(names, ["a.md", "b.md"]);
        assert_eq!(changed[0].1.len(), 2);
        assert_eq!(changed[1].1.len(), 1);
    }

    /// The concept `infra/time.md` just became `infra/clock.md`, taking its
    /// attachment `infra/time.files/pic.png` along.
    fn moved_with_attachment(body: &str) -> (MemWorkspace, [Redirect; 2]) {
        let workspace = MemWorkspace::from_files([
            ("infra/clock.md", body),
            ("infra/clock.files/pic.png", "{}"),
        ]);
        let redirects = [
            Redirect {
                from: "infra/time.md".into(),
                to: "infra/clock.md".into(),
                anchors: None,
            },
            Redirect {
                from: "infra/time.files/pic.png".into(),
                to: "infra/clock.files/pic.png".into(),
                anchors: None,
            },
        ];
        (workspace, redirects)
    }

    #[test]
    fn a_fragment_only_self_link_survives_the_attachment_redirect() {
        let body = "# T\n\nJump to [Ports](#ports) or [pic](time.files/pic.png).\n";
        let (workspace, redirects) = moved_with_attachment(body);
        let moved = Moved {
            path: "infra/clock.md",
            written_at: "infra/time.md",
        };

        let changed = rewrite_links_many(&workspace, &redirects, Some(moved)).unwrap();

        assert_eq!(
            workspace.read_to_string("infra/clock.md").unwrap(),
            "# T\n\nJump to [Ports](#ports) or [pic](/infra/clock.files/pic.png).\n"
        );
        assert_eq!(changed.len(), 1);
    }

    #[hegel::test]
    fn rewrite_links_many_never_leaves_a_link_to_a_moved_away_path(tc: hegel::TestCase) {
        use crate::okf::markdown::find_links;
        use hegel::generators;
        const TARGETS: [&str; 10] = [
            "#ports",
            "#",
            "time.md",
            "time.md#x",
            "/infra/time.md",
            "time.files/pic.png",
            "/infra/time.files/pic.png#h",
            "../infra/time.files/pic.png",
            "other.md",
            "https://example.com/x",
        ];
        let count: usize = tc.draw(generators::integers::<usize>().min_value(1).max_value(6));
        let mut body = String::from("# T\n\n");
        for _ in 0..count {
            let target: &str = tc.draw(generators::sampled_from(TARGETS.to_vec()));
            body.push_str(&format!("[l]({target})\n"));
        }
        let (workspace, redirects) = moved_with_attachment(&body);
        let moved = Moved {
            path: "infra/clock.md",
            written_at: "infra/time.md",
        };

        rewrite_links_many(&workspace, &redirects, Some(moved)).unwrap();

        let after = workspace.read_to_string("infra/clock.md").unwrap();
        for link in find_links(&after) {
            if let Some(resolved) = resolve_link(&workspace, &link.target, "infra/clock.md") {
                assert!(
                    resolved.path != "infra/time.md" && resolved.path != "infra/time.files/pic.png",
                    "{after}"
                );
            }
        }
    }

    #[hegel::test]
    fn the_one_pass_rewrite_and_its_attribution_equal_the_per_redirect_passes(tc: hegel::TestCase) {
        use hegel::generators;
        const TARGETS: [&str; 8] = [
            "#ports",
            "time.md",
            "time.md#x",
            "/infra/time.md",
            "time.files/pic.png",
            "/infra/time.files/pic.png#h",
            "other.md",
            "https://example.com/x",
        ];
        let count: usize = tc.draw(generators::integers::<usize>().min_value(1).max_value(6));
        let mut body = String::from("# T\n\n");
        for _ in 0..count {
            let target: &str = tc.draw(generators::sampled_from(TARGETS.to_vec()));
            body.push_str(&format!("[l]({target})\n"));
        }
        let redirects = [
            Redirect {
                from: "infra/time.md".into(),
                to: "infra/clock.md".into(),
                anchors: None,
            },
            Redirect {
                from: "infra/time.files/pic.png".into(),
                to: "infra/clock.files/pic.png".into(),
                anchors: None,
            },
        ];
        // A document that was not moved, so every link is read where it stands.
        let workspace = MemWorkspace::from_files([("infra/notes.md", body.as_str())]);

        let changed = rewrite_links_many(&workspace, &redirects, None).unwrap();

        let mut expected = body.clone();
        // The old attribution: each redirect judged alone on the stored text.
        let expected_applied: Vec<&Redirect> = redirects
            .iter()
            .filter(|redirect| {
                rewrite_text(
                    &workspace,
                    "infra/notes.md",
                    "infra/notes.md",
                    &body,
                    redirect,
                )
                .is_some()
            })
            .collect();
        // The old rewrite: one redirect after another (disjoint `from` paths).
        for redirect in &redirects {
            if let Some(updated) = rewrite_text(
                &workspace,
                "infra/notes.md",
                "infra/notes.md",
                &expected,
                redirect,
            ) {
                expected = updated;
            }
        }
        let after = workspace.read_to_string("infra/notes.md").unwrap();
        if changed.is_empty() {
            assert_eq!(after, body);
            assert!(expected_applied.is_empty());
        } else {
            assert_eq!(after, expected);
            assert_eq!(changed[0].1, expected_applied);
        }
    }
}
