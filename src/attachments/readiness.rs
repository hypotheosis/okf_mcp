//! The transition to "ready for attachments" (plan decision P9).
//!
//! A catalog is ready when `catalog_state.attachments_ready_at` is set. From
//! then on its `.files/` subtree is reserved: only the attachment tools write
//! there (decision P3, enforced by [`crate::write`]). A catalog that already
//! holds ordinary content under a `.files/` folder cannot become ready, since
//! that content would then be unreachable by the tools that may edit it.

use crate::app::App;
use crate::error::OkfError;
use crate::store::catalogs::{self, CatalogRow};

/// The most blocking paths [`Readiness::Blocked`] names.
const BLOCKING_PATHS_SHOWN: i64 = 20;

/// The outcome of [`try_mark_ready`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Readiness {
    /// The catalog is ready (it was, or it has just become so).
    Ready,
    /// The catalog stays as it was: these paths (sorted, at most 20) hold
    /// ordinary content under a `.files/` folder, in a current document or in
    /// an open changeset's entry that writes content. An open entry that only
    /// deletes a path does not block; the published document it deletes still
    /// does, until that deletion is published. Move or delete them, then try again.
    Blocked {
        /// The blocking paths, catalog-relative, without a leading `/`.
        paths: Vec<String>,
    },
}

/// Makes the catalog ready for attachments if nothing under a `.files/`
/// folder blocks it.
///
/// One short store transaction: the catalog's advisory lock, then its
/// `catalog_state` row `FOR UPDATE`. That conflicts with the `FOR KEY SHARE`
/// every staged write holds, so it waits for in-flight writes to commit and
/// holds new ones off until it ends; it takes no other lock, so it cannot
/// join a cycle. A catalog never becomes unready again.
///
/// This does not check `[attachments] enabled`: the callers (a publish, and
/// the first attachment tool call) do.
///
/// # Arguments
/// * `app` - the server, for the catalog's store and the clock.
/// * `catalog` - the catalog's registry row.
///
/// # Returns
/// [`Readiness::Ready`], or [`Readiness::Blocked`] naming the paths in the
/// way.
///
/// # Errors
/// [`OkfError::Refused`] when the catalog was deleted meanwhile;
/// [`OkfError::StoreUnavailable`]; [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all, fields(catalog_id = catalog.id))]
pub async fn try_mark_ready(app: &App, catalog: &CatalogRow) -> Result<Readiness, OkfError> {
    let db = app.store_db(&catalog.store).await?;
    let mut tx = db.begin().await?;
    catalogs::lock(&mut tx, catalog.id).await?;
    let already: Option<bool> = sqlx::query_scalar(
        "SELECT attachments_ready_at IS NOT NULL FROM catalog_state \
         WHERE id = $1 AND deleted_at IS NULL FOR UPDATE",
    )
    .bind(catalog.id)
    .fetch_optional(&mut tx)
    .await?;
    let Some(already) = already else {
        return Err(OkfError::Refused {
            reason: crate::store::changesets::CATALOG_GONE.to_string(),
        });
    };
    if already {
        tx.commit().await?;
        return Ok(Readiness::Ready);
    }
    // An open entry that deletes a path (`content IS NULL`) does not block: its
    // publish removes the blocker, and a legacy file that is still published is
    // caught by the `documents` branch until then.
    // A segment before the last ends in `.files`: the same rule as
    // `okf::paths::in_files_tree`, written as a regular expression.
    let blocking: Vec<String> = sqlx::query_scalar(
        "SELECT path FROM ( \
             SELECT path FROM documents WHERE catalog_id = $1 AND deleted_at IS NULL \
             UNION \
             SELECT e.path FROM changeset_entries e \
             JOIN changesets c ON c.id = e.changeset_id \
             WHERE c.catalog_id = $1 AND c.state = 'open' AND e.content IS NOT NULL \
         ) AS candidates \
         WHERE path ~ '(^|/)[^/]*\\.files/' ORDER BY path LIMIT $2",
    )
    .bind(catalog.id)
    .bind(BLOCKING_PATHS_SHOWN)
    .fetch_all(&mut tx)
    .await?;
    if !blocking.is_empty() {
        tx.commit().await?;
        return Ok(Readiness::Blocked { paths: blocking });
    }
    sqlx::query("UPDATE catalog_state SET attachments_ready_at = $2 WHERE id = $1")
        .bind(catalog.id)
        .bind(app.clock().now())
        .execute(&mut tx)
        .await?;
    tx.commit().await?;
    Ok(Readiness::Ready)
}
