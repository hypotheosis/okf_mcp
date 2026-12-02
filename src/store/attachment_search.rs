//! Full-text search over attachment text (plan Task 12).
//!
//! The text of a text attachment is captured at upload into
//! `attachment_text`, keyed by the bytes' digest, before anything is
//! published. A hit is therefore never the text row alone: it is a text row
//! reached from a *live attachment document the reader can see*, either a
//! published document or, with a changeset, one of that changeset's staged
//! manifests. That join is what keeps a staged-but-unpublished upload, a
//! deleted or purged attachment and another catalog's text out of the answer.

use crate::error::OkfError;
use crate::stores::CatalogDb;

/// The words `ts_headline` returns at most around a match; the caller cuts
/// the result to the search snippet length.
const HEADLINE: &str = "MaxFragments=1, MaxWords=30, MinWords=10, StartSel=\"\", StopSel=\"\"";

/// One attachment whose text matched.
#[derive(Debug, Clone, PartialEq, sqlx::FromRow)]
pub struct AttachmentMatch {
    /// The attachment document's path, catalog-relative (no leading `/`).
    pub path: String,
    /// The text around the match, from `ts_headline` (not yet cut).
    pub headline: String,
    /// `ts_rank` of the match, to merge catalogs.
    pub rank: f32,
}

// How the query reads a manifest: its keys are `sha256` and `incarnation`
// (a tombstone has no `incarnation`, so it never joins a blob). The regexes
// avoid a JSON cast, so one malformed document cannot fail the whole query.
// A macro, as in `changesets.rs`: `concat!` needs literals.
macro_rules! manifest_columns {
    ($alias:literal) => {
        concat!(
            "substring(convert_from(",
            $alias,
            ".content, 'UTF8') from '\"sha256\":\"([0-9a-f]{64})\"') AS hex, ",
            "substring(convert_from(",
            $alias,
            ".content, 'UTF8') from '\"incarnation\":\"([0-9a-f-]{36})\"') AS incarnation"
        )
    };
}

/// The text search. `$1` catalog id, `$2` the query, `$3` the changeset id
/// (NULL for the published view), `$4` the row cap, `$5` the headline options.
///
/// The GIN index `attachment_text_tsv` finds the matching text rows first (a
/// `MATERIALIZED` CTE makes that the planner's first step whatever the
/// catalog's size); only those are joined to the catalog's live attachment documents (a scan
/// of that catalog's primary-key range, reading `content` only for rows of
/// kind `attachment`), and `ts_headline`, the costly step, runs after the
/// `LIMIT`, on at most `$4` rows.
pub(crate) const SEARCH_SQL: &str = concat!(
    "WITH q AS (SELECT websearch_to_tsquery('simple', $2) AS query), \
     live AS ( \
         SELECT d.path, ",
    manifest_columns!("d"),
    " FROM documents d \
         WHERE d.catalog_id = $1 AND d.kind = 'attachment' AND d.deleted_at IS NULL \
           AND ($3::bigint IS NULL OR NOT EXISTS ( \
                SELECT 1 FROM changeset_entries e \
                WHERE e.changeset_id = $3 AND e.path = d.path)) \
         UNION ALL \
         SELECT e.path, ",
    manifest_columns!("e"),
    " FROM changeset_entries e \
         WHERE e.changeset_id = $3 AND e.attachment_manifest AND e.content IS NOT NULL \
           AND EXISTS (SELECT 1 FROM changesets c WHERE c.id = $3 AND c.catalog_id = $1) \
     ), \
     matched AS MATERIALIZED ( \
         SELECT t.sha256, t.text, q.query, ts_rank(t.tsv, q.query) AS rank \
         FROM q JOIN attachment_text t ON t.catalog_id = $1 AND t.tsv @@ q.query \
     ), \
     found AS ( \
         SELECT live.path, m.text, m.query, m.rank \
         FROM matched m \
         JOIN attachment_blobs b ON b.catalog_id = $1 AND b.sha256 = m.sha256 \
         JOIN live ON decode(live.hex, 'hex') = m.sha256 \
                  AND live.incarnation = b.incarnation::text \
         ORDER BY rank DESC, live.path \
         LIMIT $4 \
     ) \
     SELECT path, ts_headline('simple', text, query, $5) AS headline, rank::float4 AS rank \
     FROM found ORDER BY rank DESC, path"
);

/// The attachments of one catalog whose text matches `query`.
///
/// # Arguments
/// * `db` - the catalog's store.
/// * `catalog_id` - the catalog.
/// * `query` - free text, read as `websearch_to_tsquery('simple', ..)`.
/// * `changeset_id` - with `Some`, read through this open changeset of the
///   catalog: its staged attachments are included and its deletions
///   excluded; `None` reads what is published.
/// * `limit` - at most this many matches (0 returns none).
///
/// # Returns
/// The matches, best first, then by path. A blank query matches nothing.
///
/// # Errors
/// [`OkfError::Database`], or [`OkfError::StoreUnavailable`] when the store
/// cannot be reached.
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "attachment_search.search", catalog_id = catalog_id))]
pub async fn search(
    db: &CatalogDb,
    catalog_id: i64,
    query: &str,
    changeset_id: Option<i64>,
    limit: usize,
) -> Result<Vec<AttachmentMatch>, OkfError> {
    if query.trim().is_empty() || limit == 0 {
        return Ok(Vec::new());
    }
    let rows = sqlx::query_as::<_, AttachmentMatch>(SEARCH_SQL)
        .bind(catalog_id)
        .bind(query)
        .bind(changeset_id)
        // The limit is at most the tool's cap, far below `i64::MAX`.
        .bind(i64::try_from(limit).unwrap_or(i64::MAX))
        .bind(HEADLINE)
        .fetch_all(db.executor())
        .await?;
    Ok(rows)
}
