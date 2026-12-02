//! Catalog path rules: bundle-relative path arithmetic, which files are
//! concepts, and how a caller's concept reference resolves to a file.
//!
//! All paths here are bundle-relative with `/` separators and no leading
//! slash (`infra/time-server.md`); `/` alone is never a filesystem root.
//! Unlike `okf.py`, filesystem paths (absolute or relative to a working
//! directory) are not accepted: a server has no meaningful working directory.
//! Escapes are detected by exact `..` components ([`escapes_root`]), so a name
//! like `..a` is an ordinary component: a deliberate divergence from
//! `okf.py`'s `startswith("..")`.

use std::borrow::Cow;
use std::cmp::Ordering;
use std::sync::LazyLock;

use regex::Regex;

use crate::error::OkfError;
use crate::okf::pystr::py_strip;
use crate::okf::workspace::Workspace;

/// Markdown files that are never concepts.
pub const NON_CONCEPTS: [&str; 5] = ["index.md", "log.md", "AGENTS.md", "CLAUDE.md", "README.md"];
/// OKF's reserved filenames.
pub const RESERVED: [&str; 2] = ["index.md", "log.md"];
/// Directories the markdown walk never enters, at any depth (`okf.py`'s
/// `SKIP_DIRS`). `install/` is the catalog template's setup machinery.
pub const SKIP_DIRS: [&str; 3] = [".git", ".claude", "install"];
/// Directories the markdown walk skips at the catalog root only (`okf.py`'s
/// `SKIP_TOP`): the template's own development docs and tests. A nested
/// `infra/docs/` is walked as usual.
pub const SKIP_TOP: [&str; 2] = ["docs", "tests"];

/// Is `first`, a path's first component, repository machinery where no
/// concept may live? `okf.py`'s `SKIP_DIRS | SKIP_TOP | {"tools"}`.
#[cfg_attr(
    dylint_lib = "hyp_tracing",
    allow(
        uninstrumented_fn,
        reason = "per-element predicate or scanner called in a hot loop (parser or analysis)"
    )
)]
fn is_machinery(first: &str) -> bool {
    first == "tools" || SKIP_DIRS.contains(&first) || SKIP_TOP.contains(&first)
}

// `LazyLock` builds the value on first use and caches it: like a module-level
// `re.compile(...)` in Python, but deferred until needed.
static KEBAB_NAME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-z0-9][a-z0-9-]*\.md$").expect("KEBAB_NAME regex is valid"));

/// Python's `posixpath.normpath` for relative paths: collapses `.`, `..` and
/// repeated slashes. An empty result is `.`; leading `..` components are kept.
/// A leading `//` collapses to `/` (Python keeps `//`), which never matters
/// because callers strip leading slashes first.
///
/// # Examples
/// ```
/// use okf_mcp::okf::paths::normpath;
/// assert_eq!(normpath("infra/./hosts/../time-server.md"), "infra/time-server.md");
/// assert_eq!(normpath("../x"), "../x");
/// assert_eq!(normpath(""), ".");
/// ```
#[tracing::instrument(level = "debug", skip_all)]
pub fn normpath(path: &str) -> String {
    let absolute = path.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for component in path.split('/') {
        match component {
            "" | "." => {}
            ".." => {
                if parts.last().is_some_and(|p| *p != "..") {
                    parts.pop();
                } else if !absolute {
                    parts.push("..");
                }
            }
            other => parts.push(other),
        }
    }
    let joined = parts.join("/");
    match (absolute, joined.is_empty()) {
        (true, _) => format!("/{joined}"),
        (false, true) => ".".to_string(),
        (false, false) => joined,
    }
}

/// Does this normalized path leave the catalog (is `..` or starts with `../`)?
///
/// A component such as `..a` is an ordinary name, not a parent reference.
///
/// # Arguments
/// * `normalized` - a path already passed through [`normpath`].
///
/// # Returns
/// `true` when the path climbs above its starting directory.
#[cfg_attr(
    dylint_lib = "hyp_tracing",
    allow(
        uninstrumented_fn,
        reason = "per-element predicate or scanner called in a hot loop (parser or analysis)"
    )
)]
pub fn escapes_root(normalized: &str) -> bool {
    normalized == ".." || normalized.starts_with("../")
}

/// The directory part of a path.
///
/// # Arguments
/// * `path` - a `/`-separated path.
///
/// # Returns
/// Everything before the last `/`, or `""` for a top-level file.
#[cfg_attr(
    dylint_lib = "hyp_tracing",
    allow(
        uninstrumented_fn,
        reason = "per-element predicate or scanner called in a hot loop (parser or analysis)"
    )
)]
pub fn dirname(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(dir, _)| dir)
}

/// The final component of a path.
///
/// # Arguments
/// * `path` - a `/`-separated path.
///
/// # Returns
/// Everything after the last `/`, or the whole path if it has none.
#[cfg_attr(
    dylint_lib = "hyp_tracing",
    allow(
        uninstrumented_fn,
        reason = "per-element predicate or scanner called in a hot loop (parser or analysis)"
    )
)]
pub fn basename(path: &str) -> &str {
    path.rsplit_once('/').map_or(path, |(_, name)| name)
}

/// Joins a directory and a path (Python's `os.path.join` for two parts).
///
/// # Arguments
/// * `dir` - the directory; may be empty.
/// * `path` - the path to append; if it starts with `/` it replaces `dir`.
///
/// # Returns
/// The joined path.
#[tracing::instrument(level = "debug", skip_all)]
pub fn join(dir: &str, path: &str) -> String {
    if path.starts_with('/') || dir.is_empty() {
        path.to_string()
    } else if dir.ends_with('/') {
        format!("{dir}{path}")
    } else {
        format!("{dir}/{path}")
    }
}

/// Python's `os.path.relpath(path, start)` for two catalog-relative paths.
///
/// Python makes both paths absolute first. For two paths inside one root
/// that only drops empty and `.` components, so the result is computed on
/// the components alone.
///
/// # Arguments
/// * `path` - the target, normalized and inside the catalog (`""` is the root).
/// * `start` - the directory the result is relative to, likewise.
///
/// # Returns
/// The relative path; `.` when the two are the same.
///
/// # Examples
/// ```
/// use okf_mcp::okf::paths::relpath;
/// assert_eq!(relpath("ops/net/ntp.md", "infra"), "../ops/net/ntp.md");
/// assert_eq!(relpath("infra/clock.md", "infra"), "clock.md");
/// assert_eq!(relpath("infra", "infra"), ".");
/// ```
#[tracing::instrument(level = "debug", skip_all)]
pub fn relpath(path: &str, start: &str) -> String {
    // A nested `fn` (not a closure) so the returned slices can borrow from
    // the argument: the signature ties their lifetime to `p`'s.
    #[tracing::instrument(level = "trace", skip_all)]
    fn parts(p: &str) -> Vec<&str> {
        p.split('/')
            .filter(|part| !part.is_empty() && *part != ".")
            .collect()
    }
    let (path, start) = (parts(path), parts(start));
    // How many leading components the two share (`commonprefix`).
    let common = path.iter().zip(&start).take_while(|(a, b)| a == b).count();
    // `vec![x; n]` is `[x] * n`; then the rest of `path` follows.
    let mut relative = vec![".."; start.len() - common];
    relative.extend(&path[common..]);
    if relative.is_empty() {
        ".".to_string()
    } else {
        relative.join("/")
    }
}

/// Is `path` a root `AGENTS.md`, `CLAUDE.md` or `README.md`? `okf.py`'s
/// link analysis and `rewrite_links` skip exactly these
/// (`NON_CONCEPTS - RESERVED` at the root).
/// [`crate::okf::snapshot::SnapshotDoc::in_link_graph`] is defined as its
/// negation, so the two cannot drift apart.
///
/// # Arguments
/// * `path` - catalog-relative path.
///
/// # Returns
/// `true` for those three files at the root, `false` for every other path.
#[cfg_attr(
    dylint_lib = "hyp_tracing",
    allow(
        uninstrumented_fn,
        reason = "per-element predicate or scanner called in a hot loop (parser or analysis)"
    )
)]
pub fn outside_link_graph(path: &str) -> bool {
    !path.contains('/') && NON_CONCEPTS.contains(&path) && !RESERVED.contains(&path)
}

/// Is this markdown file a concept (not `index.md`, `log.md` or machinery docs)?
///
/// # Arguments
/// * `path` - a bundle-relative markdown path.
///
/// # Returns
/// `true` when the file's name is not in [`NON_CONCEPTS`].
#[cfg_attr(
    dylint_lib = "hyp_tracing",
    allow(
        uninstrumented_fn,
        reason = "per-element predicate or scanner called in a hot loop (parser or analysis)"
    )
)]
pub fn is_concept(path: &str) -> bool {
    !NON_CONCEPTS.contains(&basename(path))
}

/// The directory suffix that marks a concept's attachment folder (`<stem>.files`).
const FILES_DIRECTORY_SUFFIX: &str = ".files";

/// The attachment folder of a concept: `infra/x.md` owns `infra/x.files`.
///
/// # Arguments
/// * `concept` - a concept path ending in `.md`.
///
/// # Returns
/// The folder's path, without a trailing slash.
#[cfg_attr(
    dylint_lib = "hyp_tracing",
    allow(uninstrumented_fn, reason = "one-line path arithmetic")
)]
pub fn files_directory(concept: &str) -> String {
    format!(
        "{}{FILES_DIRECTORY_SUFFIX}",
        concept.strip_suffix(".md").unwrap_or(concept)
    )
}

/// Does any directory component of `path` end in `.files`? The whole subtree
/// below such a directory is reserved to the attachment operations in a ready
/// catalog (plan decision P3), whether or not the path is a valid attachment
/// path: `a.files/b.files/c.txt` and `a.files/sub/c.txt` are in the tree too.
///
/// The last component is the file itself, so `x.files` as a file name does not
/// count.
///
/// # Arguments
/// * `path` - a catalog-relative path.
///
/// # Returns
/// `true` when some ancestor segment (not the final one) ends in `.files`.
///
/// # Examples
/// ```
/// use okf_mcp::okf::paths::in_files_tree;
/// assert!(in_files_tree("a.files/notes.txt"));
/// assert!(in_files_tree("x/a.files/sub/notes.txt"));
/// assert!(!in_files_tree("a.files"));
/// assert!(!in_files_tree("a/notes.files.md"));
/// ```
#[cfg_attr(
    dylint_lib = "hyp_tracing",
    allow(
        uninstrumented_fn,
        reason = "per-element predicate or scanner called in a hot loop (parser or analysis)"
    )
)]
pub fn in_files_tree(path: &str) -> bool {
    // `rsplit_once` drops the final component, leaving the directories.
    path.rsplit_once('/').is_some_and(|(directories, _)| {
        directories
            .split('/')
            .any(|segment| segment.ends_with(FILES_DIRECTORY_SUFFIX))
    })
}

/// Orders paths the way `os.walk` with sorted names visits them: in each
/// directory, its files (sorted) come before its subdirectories (sorted).
///
/// # Examples
/// ```
/// use okf_mcp::okf::paths::walk_order;
/// let mut paths = vec!["b/x.md", "a.md", "a/z.md", "c.md"];
/// paths.sort_by(|x, y| walk_order(x, y));
/// assert_eq!(paths, ["a.md", "c.md", "a/z.md", "b/x.md"]);
/// ```
#[tracing::instrument(level = "debug", skip_all)]
pub fn walk_order(left: &str, right: &str) -> Ordering {
    // `split` is a lazy iterator, and `peekable` lets us look one item ahead
    // without consuming it: a component is a file when nothing follows it.
    let mut left_parts = left.split('/').peekable();
    let mut right_parts = right.split('/').peekable();
    loop {
        match (left_parts.next(), right_parts.next()) {
            (Some(l), Some(r)) if l == r => {}
            (Some(l), Some(r)) => {
                let left_is_file = left_parts.peek().is_none();
                let right_is_file = right_parts.peek().is_none();
                return match (left_is_file, right_is_file) {
                    (true, false) => Ordering::Less,
                    (false, true) => Ordering::Greater,
                    (true, true) | (false, false) => l.cmp(r),
                };
            }
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
        }
    }
}

/// Resolves a caller's concept reference to a bundle-relative path.
///
/// Accepts `/dir/x.md`, `dir/x.md`, `/dir/x` and `dir/x`.
///
/// # Arguments
/// * `workspace` - the catalog to look in.
/// * `reference` - the caller's reference.
///
/// # Errors
/// * [`OkfError::InvalidPath`] when the file exists but is not a concept.
/// * [`OkfError::NotFound`] when no candidate exists.
#[tracing::instrument(level = "debug", skip_all)]
pub fn resolve_concept(workspace: &dyn Workspace, reference: &str) -> Result<String, OkfError> {
    let bare = reference.trim_start_matches('/');
    // `Cow` holds either a borrowed `&str` or an owned `String`, so the first
    // candidate needs no allocation.
    let candidates = [Cow::Borrowed(bare), Cow::Owned(format!("{bare}.md"))];
    for candidate in candidates {
        let candidate = normpath(&candidate);
        if escapes_root(&candidate) || !candidate.ends_with(".md") || !workspace.is_file(&candidate)
        {
            continue;
        }
        if !is_concept(&candidate) {
            return Err(OkfError::InvalidPath {
                path: candidate,
                reason: "is not a concept document".to_string(),
            });
        }
        return Ok(candidate);
    }
    Err(OkfError::NotFound {
        path: reference.to_string(),
    })
}

/// Validates the path for a new concept (`create`, `mv`, `split` targets).
///
/// # Arguments
/// * `workspace` - the catalog.
/// * `reference` - the requested path, with or without `.md` and a leading `/`.
///
/// # Returns
/// The normalized path and, when the filename isn't short, lowercase and
/// hyphenated, a note to pass back to the caller.
///
/// # Errors
/// [`OkfError::InvalidPath`] when the path leaves the catalog, uses a
/// reserved name, or sits in machinery or a dot-directory, or, in a catalog
/// that is ready for attachments ([`Workspace::attachments_ready`]), sits in a
/// `.files` tree ([`in_files_tree`], plan decision P3); a catalog that is
/// not ready keeps accepting such a path;
/// [`OkfError::AlreadyExists`] when a concept is already there.
#[tracing::instrument(level = "debug", skip_all)]
pub fn new_concept_path(
    workspace: &dyn Workspace,
    reference: &str,
) -> Result<(String, Option<String>), OkfError> {
    let invalid = |reason: &str| OkfError::InvalidPath {
        path: reference.to_string(),
        reason: reason.to_string(),
    };
    let mut path = py_strip(reference).trim_start_matches('/').to_string();
    if !path.ends_with(".md") {
        path.push_str(".md");
    }
    let path = normpath(&path);
    if escapes_root(&path) || path.starts_with('/') {
        return Err(invalid("not a path inside the catalog"));
    }
    let name = basename(&path);
    if NON_CONCEPTS.contains(&name) {
        return Err(invalid(&format!(
            "{name} is a reserved name, not a concept"
        )));
    }
    let first = path.split('/').next().unwrap_or_default();
    if is_machinery(first) || path.split('/').any(|p| p.starts_with('.')) {
        return Err(invalid(
            "that's repository machinery, not a place for concepts",
        ));
    }
    // A ready catalog keeps the whole `.files` tree for attachments.
    if workspace.attachments_ready() && in_files_tree(&path) {
        return Err(invalid(
            "a .files directory holds a concept's attachments, not concepts; \
             choose a path outside it",
        ));
    }
    // Only a file is a taken concept. `exists` is also true for a directory
    // (`target.md/child.md` makes `target.md` one), where "edit it" would be
    // wrong advice, so that stays an `InvalidPath`, worded as `check_placement` does.
    if workspace.is_file(&path) {
        return Err(OkfError::AlreadyExists { path: path.clone() });
    }
    if workspace.is_dir(&path) {
        return Err(OkfError::InvalidPath {
            path: path.clone(),
            reason: "is a directory".to_string(),
        });
    }
    // `bool::then` runs the closure only when the bool is true, giving `Some(..)`
    // (else `None`): Python's `x if cond else None`.
    let note = (!KEBAB_NAME.is_match(name))
        .then(|| format!("{name} isn't short, lowercase and hyphenated"));
    Ok((path, note))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::okf::workspace::MemWorkspace;

    #[test]
    fn files_directory_names_the_concepts_attachment_folder() {
        assert_eq!(files_directory("infra/x.md"), "infra/x.files");
        assert_eq!(files_directory("x.md"), "x.files");
    }

    #[test]
    fn new_concept_path_refuses_a_files_directory_only_in_a_ready_catalog() {
        let not_ready = MemWorkspace::from_files([("a.md", "# A\n")]);
        let ready = MemWorkspace::from_files([("a.md", "# A\n")]).with_attachments_ready(true);

        assert!(new_concept_path(&not_ready, "a.files/b.md").is_ok());
        let refused = new_concept_path(&ready, "a.files/b.md").unwrap_err();
        assert_eq!(refused.kind(), "InvalidPath");
        assert!(new_concept_path(&ready, "b.md").is_ok());
    }

    #[test]
    fn in_files_tree_matches_any_ancestor() {
        assert!(in_files_tree("a.files/x.png"));
        assert!(in_files_tree("d/a.files/sub/x.png"));
        assert!(in_files_tree("a.files/b.files/c.txt"));
        // The last segment is the file, not a folder.
        assert!(!in_files_tree("a.files"));
        assert!(!in_files_tree("d/a.md"));
        assert!(!in_files_tree("a.filesx/b"));
    }

    /// Any path with a `.files` ancestor segment, at any depth, is in the
    /// tree; any other is not.
    #[hegel::test]
    fn in_files_tree_agrees_with_its_definition(tc: hegel::TestCase) {
        use hegel::generators;
        let count: usize = tc.draw(generators::integers::<usize>().min_value(1).max_value(5));
        let segments: Vec<String> = (0..count)
            .map(|_| {
                let name: String = tc.draw(generators::text().max_size(6));
                let name = name.replace('/', "_");
                if tc.draw(generators::booleans()) {
                    format!("{name}.files")
                } else {
                    name
                }
            })
            .collect();
        let path = segments.join("/");

        let expected = segments[..segments.len() - 1]
            .iter()
            .any(|segment| segment.ends_with(".files"));

        assert_eq!(in_files_tree(&path), expected, "{path}");
    }

    #[test]
    fn relpath_matches_os_path_relpath_for_catalog_paths() {
        let cases = [
            (("infra/clock.md", "infra"), "clock.md"),
            (("ops/net/ntp.md", "infra"), "../ops/net/ntp.md"),
            (("b", "c"), "../b"),
            (("infra", "infra"), "."),
            (("x.md", ""), "x.md"),
            (("", "a/b"), "../.."),
        ];

        // `map` over an array of tuples; each `((path, start), _)` destructures
        // one case, like Python's `for (path, start), _ in cases`.
        let results = cases.map(|((path, start), _)| relpath(path, start));

        assert_eq!(results, cases.map(|(_, expected)| expected.to_string()));
    }

    #[test]
    fn only_the_root_readmes_are_outside_the_link_graph() {
        let outside = ["AGENTS.md", "CLAUDE.md", "README.md"];
        let inside = [
            "index.md",
            "log.md",
            "infra/README.md",
            "infra/x.md",
            "a.md",
        ];

        assert!(outside.iter().all(|path| outside_link_graph(path)));
        assert!(!inside.iter().any(|path| outside_link_graph(path)));
    }

    fn workspace() -> MemWorkspace {
        MemWorkspace::from_files([
            ("index.md", "# Root\n"),
            ("infra/index.md", "# Infra\n"),
            ("infra/time-server.md", "---\ntype: Service\n---\n"),
            ("AGENTS.md", "# Agents\n"),
        ])
    }

    #[test]
    fn normpath_cases() {
        assert_eq!(normpath("a//b/./c/"), "a/b/c");
        assert_eq!(normpath("a/../../b"), "../b");
        assert_eq!(normpath("/a/../.."), "/");
        assert_eq!(normpath("."), ".");
    }

    #[test]
    fn dirname_basename_join() {
        assert_eq!(dirname("a/b/c.md"), "a/b");
        assert_eq!(dirname("c.md"), "");
        assert_eq!(basename("a/b/c.md"), "c.md");
        assert_eq!(join("", "x.md"), "x.md");
        assert_eq!(join("a", "x.md"), "a/x.md");
        assert_eq!(join("a", "/x.md"), "/x.md");
    }

    #[test]
    fn concepts_exclude_reserved_and_machinery_docs() {
        assert!(is_concept("infra/time-server.md"));
        assert!(!is_concept("infra/index.md"));
        assert!(!is_concept("AGENTS.md"));
    }

    #[test]
    fn resolve_accepts_every_spelling() {
        let ws = workspace();
        for reference in [
            "/infra/time-server.md",
            "infra/time-server.md",
            "/infra/time-server",
            "infra/time-server",
        ] {
            assert_eq!(
                resolve_concept(&ws, reference).unwrap(),
                "infra/time-server.md",
                "{reference}"
            );
        }
    }

    #[test]
    fn resolve_refuses_non_concepts_and_missing() {
        let ws = workspace();
        assert!(matches!(
            resolve_concept(&ws, "/infra/index.md"),
            Err(OkfError::InvalidPath { .. })
        ));
        assert!(matches!(
            resolve_concept(&ws, "/nope"),
            Err(OkfError::NotFound { .. })
        ));
        assert!(matches!(
            resolve_concept(&ws, "../etc/passwd"),
            Err(OkfError::NotFound { .. })
        ));
    }

    #[test]
    fn new_concept_path_rules() {
        let ws = workspace();
        assert_eq!(
            new_concept_path(&ws, "/infra/new-thing").unwrap(),
            ("infra/new-thing.md".to_string(), None)
        );
        // `SKIP_TOP` applies to the first component only, as in `okf.py`.
        assert_eq!(
            new_concept_path(&ws, "infra/docs/x").unwrap(),
            ("infra/docs/x.md".to_string(), None)
        );
        let (_, note) = new_concept_path(&ws, "infra/New_Thing.md").unwrap();
        assert!(note.is_some());
        for bad in [
            "../x",
            "infra/index.md",
            "tools/x",
            ".claude/x",
            "install/x",
            "docs/x",
            "tests/x",
            "a/.hidden/x",
            "/infra/time-server",
        ] {
            assert!(new_concept_path(&ws, bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_directory_named_like_a_concept_is_invalid_path_not_already_exists() {
        let ws = MemWorkspace::from_files([("target.md/child.md", "x"), ("a.md", "x")]);

        let directory = new_concept_path(&ws, "/target").unwrap_err();
        let file = new_concept_path(&ws, "/a").unwrap_err();

        assert!(
            matches!(&directory, OkfError::InvalidPath { path, reason }
                if path == "target.md" && reason == "is a directory"),
            "{directory:?}"
        );
        assert!(matches!(file, OkfError::AlreadyExists { .. }));
    }

    #[test]
    fn new_concept_path_strips_python_whitespace() {
        // Python's str.strip() removes U+001F; Rust's trim() does not.
        let ws = workspace();
        let (path, _) = new_concept_path(&ws, "\u{1f}infra/padded\u{1f}").unwrap();
        assert_eq!(path, "infra/padded.md");
    }

    #[test]
    fn normpath_matches_python_pairs() {
        for (input, expected) in [
            ("a//b/./c/", "a/b/c"),
            ("a/../../b", "../b"),
            ("", "."),
            ("x/..", "."),
            ("..a/b", "..a/b"),
        ] {
            assert_eq!(normpath(input), expected, "{input:?}");
        }
    }

    #[test]
    fn dotdot_prefixed_names_are_not_escapes() {
        let ws = MemWorkspace::from_files([("..a/b.md", "x")]);
        assert_eq!(resolve_concept(&ws, "..a/b").unwrap(), "..a/b.md");
        assert!(!escapes_root("..a/b") && escapes_root("../a") && escapes_root(".."));
    }

    #[hegel::test]
    fn normpath_is_idempotent(tc: hegel::TestCase) {
        use hegel::generators;
        let path: String = tc.draw(generators::text());
        let once = normpath(&path);
        assert_eq!(normpath(&once), once);
    }
}
