//! The generation-keyed change feed (issue #1676): which paths changed after
//! catalog generation N.
//!
//! Every revision is stamped with the generation its publish, import or
//! repair raised the catalog to ([`crate::store::documents::record_revision`]),
//! so "what changed after N" is a read of `revisions` with `generation > N`:
//! no clocks, and no guess at a time that matches a generation. The answer
//! is exact or says it is not: a generation in the range that wrote no
//! revision (an attachment purge, a bump from before the stamp existed, a
//! revision written by a replica of the release before it) makes the range
//! incomplete, and the client falls back to a full invalidation.

use sqlx::FromRow;

use crate::error::OkfError;
use crate::stores::CatalogDb;

/// The most paths one page of [`changes_since`] holds.
pub const CHANGES_MAX: u32 = 1000;

/// The page size of [`changes_since`] when the caller names none.
pub const CHANGES_DEFAULT: u32 = 200;

/// What happened to a path in the range: it was written (created, changed
/// or imported), or it was deleted. A path created and then deleted in the
/// range is `Delete`: a client holding no copy has nothing to drop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeOp {
    /// The path holds a document now that differs from (or is new since)
    /// generation N: read it again.
    Update,
    /// The path holds no document now: drop any copy.
    Delete,
}

impl ChangeOp {
    /// The spelling the API and the tool write.
    ///
    /// # Returns
    /// `update` or `delete`.
    #[tracing::instrument(level = "trace", skip_all)]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Update => "update",
            Self::Delete => "delete",
        }
    }
}

/// One path that changed in the range, at its latest change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangedPath {
    /// Catalog-relative path, as stored (no leading `/`).
    pub path: String,
    /// What the latest change did.
    pub op: ChangeOp,
    /// The generation of that latest change.
    pub generation: i64,
}

/// A row of the page query.
#[derive(Debug, FromRow)]
struct ChangedRow {
    /// The path.
    path: String,
    /// The latest revision's op in the range (`create`, `update`, `delete`
    /// or `import`).
    op: String,
    /// That revision's generation.
    generation: i64,
}

/// Where a page of [`changes_since`] continues: the `since` the read asked
/// about, the generation the first page answered for, and the last path it
/// listed. Pinning the generation keeps every page of one read at the same
/// upper bound, so a publish between two pages cannot reorder or repeat a
/// path. Naming `since` ties the cursor to its read: it is refused with any
/// other `since`. It is not trusted as proof of anything else: every page
/// checks the range again, and the cursor's path must be one the range
/// changed in this catalog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangesCursor {
    /// The `since_generation` of the read this continues.
    pub since: i64,
    /// The generation the first page was read at.
    pub generation: i64,
    /// The last path of the page before, as stored.
    pub path: String,
}

impl ChangesCursor {
    /// The cursor as the API writes it: `<since>:<generation>:<path>`, the
    /// path as stored. The numbers come first because they hold no `:`.
    ///
    /// # Returns
    /// The text [`ChangesCursor::parse`] reads back.
    #[tracing::instrument(level = "trace", skip_all)]
    pub fn text(&self) -> String {
        format!("{}:{}:{}", self.since, self.generation, self.path)
    }

    /// Reads a cursor [`ChangesCursor::text`] wrote.
    ///
    /// # Arguments
    /// * `text` - the `after` argument.
    ///
    /// # Errors
    /// [`OkfError::NotFound`] for text that is not a cursor: like a cursor
    /// naming no path, it continues nothing.
    #[tracing::instrument(level = "trace", skip_all)]
    pub fn parse(text: &str) -> Result<Self, OkfError> {
        // `splitn(3, ..)` splits at the first two `:`; a path may hold more.
        let mut parts = text.splitn(3, ':');
        parts
            .next()
            .zip(parts.next())
            .zip(parts.next())
            .and_then(|((since, generation), path)| {
                let since = since.parse::<i64>().ok()?;
                let generation = generation.parse::<i64>().ok()?;
                (!path.is_empty() && since >= 0 && generation >= since).then(|| Self {
                    since,
                    generation,
                    path: path.to_string(),
                })
            })
            .ok_or_else(|| OkfError::NotFound {
                path: format!("changes after {text}"),
            })
    }
}

/// One page of [`changes_since`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangesPage {
    /// The generation this read is exact for: the catalog's current one on
    /// the first page, the same on every later page. A client stores it
    /// once it has applied every page.
    pub generation: i64,
    /// `false` when the store cannot list the range exactly (the paths are
    /// then left out): the client must invalidate everything it holds.
    pub complete: bool,
    /// The paths, in path order, each once at its latest change.
    pub paths: Vec<ChangedPath>,
    /// The last path's place when more follow, else `None`.
    pub next: Option<ChangesCursor>,
}

/// The catalog's current generation.
const CURRENT_SQL: &str = "SELECT generation FROM catalog_state WHERE id = $1";

/// How many distinct generations in `($2, $3]` have a stamped revision. The
/// range is exact when this equals `$3 - $2`: every bump left a row.
const STAMPED_SQL: &str = "SELECT count(DISTINCT generation) FROM revisions \
     WHERE catalog_id = $1 AND generation > $2 AND generation <= $3";

/// Whether `$4` is a path with a revision in `($2, $3]` of catalog `$1`.
const CURSOR_SQL: &str = "SELECT EXISTS (SELECT 1 FROM revisions \
     WHERE catalog_id = $1 AND generation > $2 AND generation <= $3 AND path = $4)";

/// A page: each path past `$4` with a revision in `($2, $3]`, at its latest
/// revision there, in path order. `revisions_catalog_generation` finds the
/// range; the sort and `DISTINCT ON` keep one row per path. `$5` is the
/// page size.
const PAGE_SQL: &str = "SELECT DISTINCT ON (path) path, op, generation FROM revisions \
     WHERE catalog_id = $1 AND generation > $2 AND generation <= $3 AND path > $4 \
     ORDER BY path, revision DESC LIMIT $5";

/// The paths of a catalog that changed in publishes after generation
/// `since`, once each at their latest change, in path order.
///
/// Every page checks the range again, so a forged cursor cannot make an
/// incomplete range look complete.
///
/// The answer is for the catalog's generation at the first page
/// ([`ChangesPage::generation`]); later pages keep it. It is `complete` only
/// when every generation after `since` left a stamped revision: a bump that
/// wrote none (an attachment purge), one from before the stamp existed, or
/// a `since` newer than the catalog (a client holding another incarnation's
/// number) leaves it incomplete, with no paths.
///
/// # Arguments
/// * `db` - the catalog's store.
/// * `catalog_id` - the catalog.
/// * `since` - the generation the client last saw; `0` or more.
/// * `after` - the previous page's `next`, or `None` for the first page.
/// * `limit` - the page size, 1..=[`CHANGES_MAX`].
///
/// # Returns
/// The page.
///
/// # Errors
/// [`OkfError::Refused`] for a `since` below 0 or a `limit` outside
/// 1..=[`CHANGES_MAX`]; [`OkfError::NotFound`] for a catalog with no state
/// row, or a cursor that continues nothing here (another `since`, a path
/// the range did not change in this catalog); [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "changes.changes_since", catalog_id = catalog_id))]
pub async fn changes_since(
    db: &CatalogDb,
    catalog_id: i64,
    since: i64,
    after: Option<&ChangesCursor>,
    limit: u32,
) -> Result<ChangesPage, OkfError> {
    if since < 0 {
        return Err(OkfError::Refused {
            reason: "since_generation must be 0 or more".to_string(),
        });
    }
    if !(1..=CHANGES_MAX).contains(&limit) {
        return Err(OkfError::Refused {
            reason: format!("the page size must be 1..={CHANGES_MAX}"),
        });
    }
    let current: i64 = sqlx::query_scalar(CURRENT_SQL)
        .bind(catalog_id)
        .fetch_optional(db.executor())
        .await?
        .ok_or_else(|| OkfError::NotFound {
            path: format!("catalog {catalog_id}"),
        })?;
    // A later page answers for the generation its first page did (never
    // above what is committed now), for the `since` its first page named.
    let until = match after {
        Some(cursor) if cursor.since != since => {
            return Err(OkfError::NotFound {
                path: format!(
                    "changes after {} for another since_generation",
                    cursor.text()
                ),
            })
        }
        Some(cursor) => cursor.generation.min(current),
        None => current,
    };
    let nothing = |complete| ChangesPage {
        generation: until,
        complete,
        paths: Vec::new(),
        next: None,
    };
    if since > until {
        return Ok(nothing(false));
    }
    // Every page checks the whole range: a cursor is text the caller sends,
    // so it proves nothing about the range it names.
    if since < until {
        let stamped: i64 = sqlx::query_scalar(STAMPED_SQL)
            .bind(catalog_id)
            .bind(since)
            .bind(until)
            .fetch_one(db.executor())
            .await?;
        if stamped != until - since {
            return Ok(nothing(false));
        }
    }
    // A cursor names the last path of the page before: one this catalog's
    // range changed. An unknown path (or another catalog's) continues nothing.
    if let Some(cursor) = after {
        let known: bool = sqlx::query_scalar(CURSOR_SQL)
            .bind(catalog_id)
            .bind(since)
            .bind(until)
            .bind(&cursor.path)
            .fetch_one(db.executor())
            .await?;
        if !known {
            return Err(OkfError::NotFound {
                path: format!("changes after {}", cursor.text()),
            });
        }
    }
    let rows = if since == until {
        Vec::new()
    } else {
        // One row past the page says whether another page follows.
        sqlx::query_as::<_, ChangedRow>(PAGE_SQL)
            .bind(catalog_id)
            .bind(since)
            .bind(until)
            .bind(after.map_or("", |cursor| cursor.path.as_str()))
            .bind(i64::from(limit) + 1)
            .fetch_all(db.executor())
            .await?
    };
    let mut paths: Vec<ChangedPath> = rows
        .into_iter()
        .map(|row| ChangedPath {
            op: if row.op == "delete" {
                ChangeOp::Delete
            } else {
                ChangeOp::Update
            },
            path: row.path,
            generation: row.generation,
        })
        .collect();
    // `usize::try_from` cannot fail for a value up to 1000; `unwrap_or`
    // keeps the code free of a panic path anyway.
    let next = if paths.len() > usize::try_from(limit).unwrap_or(usize::MAX) {
        paths.pop();
        paths.last().map(|last| ChangesCursor {
            since,
            generation: until,
            path: last.path.clone(),
        })
    } else {
        None
    };
    Ok(ChangesPage {
        generation: until,
        complete: true,
        paths,
        next,
    })
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, HashMap};

    use chrono::Utc;
    use sqlx::PgPool;

    use super::*;
    use crate::archive::files;
    use crate::db::test_db;
    use crate::store::audit::AuditActor;
    use crate::store::catalogs::{self, NewCatalog};
    use crate::store::import::{import, ImportOptions, ImportScope};

    /// Creates catalog `name`, returning its id.
    async fn catalog(pool: &PgPool, name: &str) -> i64 {
        catalogs::create(
            pool,
            &NewCatalog {
                name,
                display_name: &crate::labels::DisplayName::default(),
                description: "",
                owner_team: crate::db::TEST_TEAM,
            },
            &AuditActor::cli(),
            Utc::now(),
        )
        .await
        .unwrap()
        .id
    }

    /// Replaces catalog `name`'s contents with `entries`.
    async fn replace(pool: &PgPool, name: &str, entries: &[(&str, &str)]) {
        let options = ImportOptions {
            replace: true,
            scope: ImportScope::Everything,
            expect_generation: None,
            expect_catalog_id: None,
            actor: "tester",
            audit: &AuditActor::cli(),
            now: Utc::now(),
        };
        import(&CatalogDb::main_of(pool), name, files(entries), &options)
            .await
            .unwrap();
    }

    /// The catalog's live documents: path to text.
    async fn live(pool: &PgPool, catalog_id: i64) -> BTreeMap<String, String> {
        let rows: Vec<(String, Vec<u8>)> = sqlx::query_as(
            "SELECT path, content FROM catalog.documents \
             WHERE catalog_id = $1 AND deleted_at IS NULL",
        )
        .bind(catalog_id)
        .fetch_all(&crate::db::store_pool(pool))
        .await
        .unwrap();
        rows.into_iter()
            .map(|(path, content)| (path, String::from_utf8(content).unwrap()))
            .collect()
    }

    /// Every page of `changes_since` at `limit`, followed to the end: the
    /// generation (the same on every page), completeness and the paths.
    async fn every_path(
        pool: &PgPool,
        catalog_id: i64,
        since: i64,
        limit: u32,
    ) -> (i64, bool, Vec<ChangedPath>) {
        let db = CatalogDb::main_of(pool);
        let mut after = None;
        let mut all = Vec::new();
        let mut generations = Vec::new();
        let mut complete = true;
        for _ in 0..200 {
            let page = changes_since(&db, catalog_id, since, after.as_ref(), limit)
                .await
                .unwrap();
            generations.push(page.generation);
            complete &= page.complete;
            all.extend(page.paths);
            match page.next {
                Some(next) => after = Some(next),
                None => break,
            }
        }
        assert!(generations.windows(2).all(|pair| pair[0] == pair[1]));
        (generations[0], complete, all)
    }

    /// A small deterministic generator (no external seed): the next state.
    fn step(state: &mut u64) -> u64 {
        *state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        *state >> 33
    }

    /// For any sequence of imports that add, change and delete paths, the
    /// feed after N is exactly the model's: each path that changed in a
    /// generation above N, once, at its latest change.
    #[tokio::test(flavor = "multi_thread")]
    async fn changes_after_any_generation_match_a_model_of_the_catalog() {
        let db = test_db().await;
        let id = catalog(&db.pool, "pg").await;
        let mut model = live(&db.pool, id).await;
        let mut history: Vec<(i64, BTreeMap<String, ChangeOp>)> = Vec::new();
        let mut generation = 0_i64;
        let mut seed = 7_u64;
        for _ in 0..25 {
            // Each of six paths: absent, or one of three texts.
            let mut next: BTreeMap<String, String> = BTreeMap::new();
            for index in 0..6 {
                let pick = step(&mut seed) % 4;
                if pick > 0 {
                    next.insert(format!("n/p{index}.md"), format!("# Text {pick}\n"));
                }
            }
            let mut changed = BTreeMap::new();
            for (path, text) in &next {
                if model.get(path) != Some(text) {
                    changed.insert(path.clone(), ChangeOp::Update);
                }
            }
            for path in model.keys().filter(|path| !next.contains_key(*path)) {
                changed.insert(path.clone(), ChangeOp::Delete);
            }
            let entries: Vec<(&str, &str)> = next
                .iter()
                .map(|(path, text)| (path.as_str(), text.as_str()))
                .collect();
            replace(&db.pool, "pg", &entries).await;
            if !changed.is_empty() {
                generation += 1;
                history.push((generation, changed));
            }
            model = next;
        }
        assert!(generation > 10, "the sequence made changes");

        for since in 0..=generation {
            let mut expected: HashMap<String, (ChangeOp, i64)> = HashMap::new();
            for (at, changed) in history.iter().filter(|(at, _)| *at > since) {
                for (path, op) in changed {
                    expected.insert(path.clone(), (*op, *at));
                }
            }
            let (answered, complete, paths) = every_path(&db.pool, id, since, 4).await;
            let got: HashMap<String, (ChangeOp, i64)> = paths
                .iter()
                .map(|changed| (changed.path.clone(), (changed.op, changed.generation)))
                .collect();
            assert_eq!(answered, generation);
            assert!(complete, "since {since}");
            assert_eq!(paths.len(), got.len(), "a path once, since {since}");
            assert_eq!(got, expected, "since {since}");
            let names: Vec<&str> = paths.iter().map(|changed| changed.path.as_str()).collect();
            assert!(names.windows(2).all(|pair| pair[0] < pair[1]), "path order");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_bump_that_wrote_no_revision_makes_the_range_incomplete() {
        let db = test_db().await;
        let id = catalog(&db.pool, "pg").await;
        replace(&db.pool, "pg", &[("a.md", "# A\n")]).await;
        // As an attachment purge raises it: a generation, and no revision.
        sqlx::query("UPDATE catalog.catalog_state SET generation = generation + 1 WHERE id = $1")
            .bind(id)
            .execute(&crate::db::store_pool(&db.pool))
            .await
            .unwrap();
        replace(&db.pool, "pg", &[("a.md", "# A2\n")]).await;

        let from_start = every_path(&db.pool, id, 0, 10).await;
        let across = every_path(&db.pool, id, 1, 10).await;
        let after = every_path(&db.pool, id, 2, 10).await;

        assert_eq!(
            (from_start.0, from_start.1, from_start.2.len()),
            (3, false, 0)
        );
        assert_eq!((across.1, across.2.len()), (false, 0));
        let listed: Vec<_> = after
            .2
            .iter()
            .map(|c| (c.path.as_str(), c.generation))
            .collect();
        assert!(after.1);
        assert_eq!(listed, [("a.md", 3)]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_revision_without_a_stamp_makes_the_range_incomplete() {
        let db = test_db().await;
        let id = catalog(&db.pool, "pg").await;
        replace(&db.pool, "pg", &[("a.md", "# A\n")]).await;
        // As a revision from before the stamp, or from an older replica.
        sqlx::query("UPDATE catalog.revisions SET generation = NULL WHERE catalog_id = $1")
            .bind(id)
            .execute(&crate::db::store_pool(&db.pool))
            .await
            .unwrap();

        let (generation, complete, paths) = every_path(&db.pool, id, 0, 10).await;
        let (_, current, _) = every_path(&db.pool, id, generation, 10).await;

        assert_eq!((generation, complete, paths.len()), (1, false, 0));
        assert!(current, "nothing after the current generation is complete");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_since_newer_than_the_catalog_is_incomplete_and_a_bad_page_is_refused() {
        let db = test_db().await;
        let id = catalog(&db.pool, "pg").await;
        replace(&db.pool, "pg", &[("a.md", "# A\n")]).await;
        let store = CatalogDb::main_of(&db.pool);

        let ahead = changes_since(&store, id, 99, None, 10).await.unwrap();
        let negative = changes_since(&store, id, -1, None, 10).await.unwrap_err();
        let empty = changes_since(&store, id, 0, None, 0).await.unwrap_err();
        let huge = changes_since(&store, id, 0, None, CHANGES_MAX + 1)
            .await
            .unwrap_err();
        let unknown = changes_since(&store, id + 1000, 0, None, 10)
            .await
            .unwrap_err();

        assert_eq!((ahead.generation, ahead.complete), (1, false));
        assert!(ahead.paths.is_empty());
        assert!(matches!(negative, OkfError::Refused { .. }));
        assert!(matches!(empty, OkfError::Refused { .. }));
        assert!(matches!(huge, OkfError::Refused { .. }));
        assert!(matches!(unknown, OkfError::NotFound { .. }));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_later_page_keeps_the_generation_of_the_first() {
        let db = test_db().await;
        let id = catalog(&db.pool, "pg").await;
        replace(
            &db.pool,
            "pg",
            &[("a.md", "# A\n"), ("b.md", "# B\n"), ("c.md", "# C\n")],
        )
        .await;
        let store = CatalogDb::main_of(&db.pool);
        let first = changes_since(&store, id, 0, None, 2).await.unwrap();
        // A publish lands between the pages.
        replace(
            &db.pool,
            "pg",
            &[("a.md", "# A\n"), ("b.md", "# B\n"), ("c.md", "# C2\n")],
        )
        .await;

        let second = changes_since(&store, id, 0, first.next.as_ref(), 10)
            .await
            .unwrap();

        let all: Vec<&ChangedPath> = first.paths.iter().chain(&second.paths).collect();
        assert_eq!((first.generation, second.generation), (1, 1));
        assert!(first.next.is_some());
        assert!(second.next.is_none());
        // The publish between the pages is above the bound: not listed, and
        // `c.md` shows its change at generation 1.
        assert!(all.iter().all(|changed| changed.generation == 1));
        assert!(all.iter().any(|changed| changed.path == "c.md"));
        let names: Vec<&str> = all.iter().map(|changed| changed.path.as_str()).collect();
        assert!(names.windows(2).all(|pair| pair[0] < pair[1]), "{names:?}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_forged_or_reused_cursor_cannot_make_an_incomplete_range_look_complete() {
        let db = test_db().await;
        let id = catalog(&db.pool, "pg").await;
        let other = catalog(&db.pool, "other").await;
        replace(&db.pool, "pg", &[("a.md", "# A\n"), ("b.md", "# B\n")]).await;
        replace(&db.pool, "other", &[("z.md", "# Z\n")]).await;
        let store = CatalogDb::main_of(&db.pool);
        let first = changes_since(&store, id, 0, None, 1).await.unwrap();
        let issued = first.next.clone().expect("a second page");
        let cursor = |since, generation, path: &str| ChangesCursor {
            since,
            generation,
            path: path.to_string(),
        };

        // On a complete range, a well-formed cursor that names no changed
        // path (unknown, or another catalog's) continues nothing.
        let unknown = changes_since(&store, id, 0, Some(&cursor(0, 1, "nonexistent")), 10).await;
        let foreign = changes_since(&store, id, 0, Some(&cursor(0, 1, "z.md")), 10).await;
        // An issued cursor reused with another since is refused.
        let reused = changes_since(&store, id, 1, Some(&issued), 10).await;
        assert!(matches!(unknown, Err(OkfError::NotFound { .. })));
        assert!(matches!(foreign, Err(OkfError::NotFound { .. })));
        assert!(matches!(reused, Err(OkfError::NotFound { .. })));
        let own = changes_since(&store, other, 0, Some(&cursor(0, 1, "z.md")), 10)
            .await
            .unwrap();
        assert!(own.complete, "its own catalog's cursor still works");

        // A bump with no revision: (0, 2] is incomplete from now on, and a
        // forged cursor naming generation 2 cannot say otherwise. The issued
        // cursor stays pinned to generation 1, which is still exact.
        sqlx::query("UPDATE catalog.catalog_state SET generation = generation + 1 WHERE id = $1")
            .bind(id)
            .execute(&crate::db::store_pool(&db.pool))
            .await
            .unwrap();
        let forged = changes_since(&store, id, 0, Some(&cursor(0, 2, "a.md")), 10)
            .await
            .unwrap();
        assert!(!forged.complete && forged.paths.is_empty());
        let still = changes_since(&store, id, 0, Some(&issued), 10)
            .await
            .unwrap();
        assert!(still.complete && still.generation == 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn starter_files_are_generation_zero_not_a_change_after_it() {
        let db = test_db().await;
        let id = catalog(&db.pool, "pg").await;

        let (generation, complete, paths) = every_path(&db.pool, id, 0, 10).await;

        assert_eq!((generation, complete, paths.len()), (0, true, 0));
    }

    #[test]
    fn a_cursor_reads_back_what_it_wrote_even_for_a_path_with_a_colon() {
        let cursor = ChangesCursor {
            since: 4,
            generation: 12,
            path: "notes/a:b.md".to_string(),
        };

        let parsed = ChangesCursor::parse(&cursor.text()).unwrap();

        assert_eq!(parsed, cursor);
    }

    #[test]
    fn text_that_is_not_a_cursor_continues_nothing() {
        let bad = [
            "", "x", "3:", "3:4:", ":a.md", "x:a.md", "-1:a.md", "3:a.md", "5:4:a.md",
        ];

        let errors: Vec<_> = bad.iter().map(|text| ChangesCursor::parse(text)).collect();

        assert!(errors
            .iter()
            .all(|result| matches!(result, Err(OkfError::NotFound { .. }))));
    }

    #[test]
    fn the_ops_are_spelled_update_and_delete() {
        assert_eq!(ChangeOp::Update.as_str(), "update");
        assert_eq!(ChangeOp::Delete.as_str(), "delete");
    }
}
