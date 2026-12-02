//! The email every owner of a catalog's owner team gets when an operator acts
//! on the catalog (an unlock, an admin attachment purge). One helper, so each
//! notice reaches the same people the same way: queued inside the caller's
//! transaction, so a change that rolls back mails nobody and nothing is
//! awaited after the commit.

use chrono::{DateTime, Utc};
use sqlx::PgConnection;

use crate::error::OkfError;
use crate::labels::catalog_label;
use crate::mail::queue;
use crate::mail::templates::Template;
use crate::store::settings::Brand;

/// Queues a notice to every owner of the catalog's owner team that has an
/// address, inside the caller's transaction. An unowned or deleted catalog
/// mails nobody.
///
/// # Arguments
/// * `conn` - the caller's transaction (`&mut tx`).
/// * `catalog_id` - the catalog.
/// * `now` - the server clock: the start of each mail's retry window.
/// * `brand_defaults` - the config's branding defaults.
/// * `template` - builds the mail from the catalog's label (its display name,
///   else its description, never the slug).
///
/// # Returns
/// How many owners were mailed.
///
/// # Errors
/// [`OkfError::Database`] or a failed mail insert; the caller's change fails
/// with it.
#[tracing::instrument(level = "trace", skip_all, fields(db.system.name = "postgresql", db.operation.name = "owner_notices.notify_owners", catalog_id = catalog_id))]
pub(crate) async fn notify_owners(
    conn: &mut PgConnection,
    catalog_id: i64,
    now: DateTime<Utc>,
    brand_defaults: &Brand,
    template: impl FnOnce(String) -> Template,
) -> Result<usize, OkfError> {
    let owners: Vec<String> = sqlx::query_scalar(
        "SELECT u.email::text FROM catalogs c \
         JOIN team_members m ON m.team_id = c.owner_team_id AND m.role = 'owner' \
         JOIN users u ON u.id = m.user_id \
         WHERE c.id = $1 AND u.email IS NOT NULL ORDER BY u.email",
    )
    .bind(catalog_id)
    .fetch_all(&mut *conn)
    .await?;
    if owners.is_empty() {
        return Ok(0);
    }
    // The label, never the slug.
    let (display_name, description): (String, String) =
        sqlx::query_as("SELECT display_name, description FROM catalogs WHERE id = $1")
            .bind(catalog_id)
            .fetch_one(&mut *conn)
            .await?;
    let template = template(catalog_label(&display_name, &description));
    for owner in &owners {
        queue::enqueue_in(&mut *conn, owner, &template, now, brand_defaults).await?;
    }
    Ok(owners.len())
}
