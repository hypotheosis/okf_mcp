//! The application-side backfill of `catalog.revisions.user_id` (issue
//! #1054), for what the SQL backfill (`0004_revisions_user_backfill.sql`)
//! cannot reach.
//!
//! The SQL joins `public.api_keys`, which only the account database holds,
//! so it fills the `main` store's revisions published through a key and
//! nothing else. This backfill covers the rest:
//!
//! * the revisions of every other store, whose database has no account
//!   table: each changeset's `key_id` is resolved to `users.id` through the
//!   account database ([`changesets::opener_users`]), and the store's
//!   revisions are updated from that answer;
//! * the revisions published from a console session, whose changeset names
//!   `session:<user name>` ([`crate::auth::SESSION_KEY_PREFIX`]) instead of a
//!   key row: the name is looked up in `users` (a name is unique, so it can
//!   match at most one user), and only a user that still exists is used.
//!
//! A key id that resolves to nothing (the key or its user was deleted, the
//! name is unknown) is left alone: the revision keeps a null `user_id`, and
//! nothing is guessed. A revision with no changeset (an import) also stays
//! null.
//!
//! It touches only `user_id IS NULL`, so it is idempotent and never
//! overwrites a person a publish recorded. It runs as the per-store
//! housekeeping task `backfill_revision_users` (see [`crate::housekeeping`]),
//! so the cluster runs it once per store and slot, and a store that is down
//! fails only its own job.
//!
//! It is safe beside live traffic. Each store transaction is one short
//! `UPDATE` of at most [`Batch::rows`] revisions, under the bounded waits of
//! [`crate::stores::bounded`], and the account database is read between
//! them, never while a store transaction is open. Each `UPDATE` takes ROW
//! EXCLUSIVE on `revisions`, which blocks neither reads nor publishes.

use std::collections::HashMap;

use crate::error::OkfError;
use crate::store::changesets;
use crate::stores::bounded::{backstop, store_tx, Limits};
use crate::stores::{AccountDb, CatalogDb};

/// How much one statement and one resolution may take.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Batch {
    /// Distinct key ids resolved against the account database per round.
    pub keys: i64,
    /// Revisions one `UPDATE` (one store transaction) may set.
    pub rows: i64,
}

/// The sizes the housekeeping task uses.
pub const BATCH: Batch = Batch {
    keys: 200,
    rows: 1000,
};

/// What one run did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Report {
    /// Revisions that got a user.
    pub updated: u64,
    /// `UPDATE` statements that set at least one revision.
    pub batches: u64,
}

/// The next (up to `limit`) key ids after `after`, in order, whose
/// changesets have a revision with no user.
///
/// # Arguments
/// * `db` - the store.
/// * `after` - the last key id of the previous round (empty for the first).
/// * `limit` - how many to return at most.
/// * `limits` - the bounds on the statement.
///
/// # Returns
/// The distinct key ids, ascending.
///
/// # Errors
/// [`OkfError::StoreUnavailable`], [`OkfError::Database`] or `Busy`.
#[tracing::instrument(level = "debug", skip_all)]
async fn next_keys(
    db: &CatalogDb,
    after: &str,
    limit: i64,
    limits: Limits,
) -> Result<Vec<String>, OkfError> {
    backstop(limits, async {
        let mut tx = store_tx(db, limits.wait).await?;
        // `EXISTS` probes `revisions_changeset_id` per changeset, so a store
        // with few unset revisions is not scanned whole.
        let keys = sqlx::query_scalar(
            "SELECT c.key_id FROM catalog.changesets c \
              WHERE c.key_id > $1 \
                AND EXISTS (SELECT 1 FROM catalog.revisions r \
                             WHERE r.changeset_id = c.id AND r.user_id IS NULL) \
              GROUP BY c.key_id ORDER BY c.key_id LIMIT $2",
        )
        .bind(after)
        .bind(limit)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await.map_err(|error| db.classify(error))?;
        Ok(keys)
    })
    .await
}

/// Sets `user_id` on up to `rows` revisions of the changesets of `key_id`
/// that have none, in one short transaction.
///
/// # Returns
/// How many were set.
///
/// # Errors
/// [`OkfError::StoreUnavailable`], [`OkfError::Database`] or `Busy`.
#[tracing::instrument(level = "debug", skip_all)]
async fn set_batch(
    db: &CatalogDb,
    key_id: &str,
    user_id: &str,
    rows: i64,
    limits: Limits,
) -> Result<u64, OkfError> {
    backstop(limits, async {
        let mut tx = store_tx(db, limits.wait).await?;
        // The primary key picks the rows; `user_id IS NULL` is checked again
        // by the outer statement, so a publish that set a person since is
        // never overwritten.
        let done = sqlx::query(
            "UPDATE catalog.revisions r SET user_id = $2 \
              WHERE r.user_id IS NULL \
                AND (r.catalog_id, r.path, r.revision) IN ( \
                    SELECT v.catalog_id, v.path, v.revision \
                      FROM catalog.revisions v \
                      JOIN catalog.changesets c ON c.id = v.changeset_id \
                     WHERE c.key_id = $1 AND v.user_id IS NULL LIMIT $3)",
        )
        .bind(key_id)
        .bind(user_id)
        .bind(rows)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        tx.commit().await.map_err(|error| db.classify(error))?;
        Ok(done)
    })
    .await
}

/// Resolves `keys` against the account database, under the backstop.
///
/// # Errors
/// [`OkfError::Database`] or `Busy`.
#[tracing::instrument(level = "debug", skip_all)]
async fn resolve(
    accounts: &AccountDb,
    keys: &[String],
    limits: Limits,
) -> Result<HashMap<String, String>, OkfError> {
    let refs: Vec<&str> = keys.iter().map(String::as_str).collect();
    backstop(limits, changesets::opener_users(accounts, &refs)).await
}

/// Backfills `revisions.user_id` on `db` for every revision whose changeset's
/// key (or console session) names a user that exists now.
///
/// Rounds of at most `batch.keys` key ids: resolve them through `accounts`,
/// then update each resolved key's revisions `batch.rows` at a time. A key
/// that resolves to nothing is skipped (its revisions stay null) and is not
/// asked about again in this run, because the next round starts after it.
///
/// # Arguments
/// * `db` - the store to backfill.
/// * `accounts` - the account database, which holds the keys and users.
/// * `batch` - the batch sizes ([`BATCH`] outside tests).
/// * `limits` - the bounds on each step.
///
/// # Returns
/// What was set.
///
/// # Errors
/// The first failure of a step: [`OkfError::StoreUnavailable`] for a store
/// that cannot be reached, [`OkfError::Database`], or `Busy`. Revisions set
/// before it stay set; a rerun continues.
#[tracing::instrument(level = "debug", skip_all)]
pub async fn backfill(
    db: &CatalogDb,
    accounts: &AccountDb,
    batch: Batch,
    limits: Limits,
) -> Result<Report, OkfError> {
    let mut report = Report::default();
    let mut after = String::new();
    loop {
        let keys = next_keys(db, &after, batch.keys, limits).await?;
        let Some(last) = keys.last() else {
            return Ok(report);
        };
        after.clone_from(last);
        let users = resolve(accounts, &keys, limits).await?;
        for (key_id, user_id) in &users {
            loop {
                let done = set_batch(db, key_id, user_id, batch.rows, limits).await?;
                report.updated += done;
                report.batches += u64::from(done > 0);
                // `try_from`: `rows` is positive, so a short batch means
                // the key has no more unset revisions.
                if i64::try_from(done).map_or(false, |done| done < batch.rows) {
                    break;
                }
            }
        }
        if i64::try_from(keys.len()).map_or(true, |len| len < batch.keys) {
            return Ok(report);
        }
    }
}
