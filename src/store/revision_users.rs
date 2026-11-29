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
//!   account database, and the store's
//!   revisions are updated from that answer;
//! * the revisions published from a console session, whose changeset names
//!   `session:<user name>` ([`crate::auth::SESSION_KEY_PREFIX`]) instead of a
//!   key row: the name is looked up in `users` (a name is unique, so it can
//!   match at most one user), and only a user that still exists is used, and
//!   only for revisions made at or after the user's `created_at`. A user
//!   deleted and a new one created under the same name must not inherit the
//!   first one's console edits, so a revision older than the user now
//!   holding the name keeps a null.
//!
//! The steady state: once a store is filled, a daily run reads the partial
//! index `revisions_changeset_unset` (catalog migration 0006) for the
//! changesets that still have a revision with no user, and nothing else of
//! `revisions`. Revisions that stay null for good (a key no user owns, a
//! name that matches no user, an edit made before the user who now holds
//! the name existed, an import) keep their entries, so their changesets'
//! key ids are resolved again against the account database each day, 200
//! at a time. That is one small read of `api_keys` and `users` per round and
//! no write; remembering which ids are permanently unresolvable would need a
//! marker per changeset and is not built. A deleted key is not asked about
//! at all once its store cleanup has cleared `changesets.key_id`.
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

use chrono::{DateTime, Utc};

use crate::error::OkfError;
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

/// The statement behind [`next_keys`]: `$1` the last key id of the previous
/// round, `$2` the limit. `EXISTS` probes the partial index
/// `revisions_changeset_unset` (catalog migration 0006), which holds only
/// the revisions with no user, so a changeset whose revisions are all
/// filled is answered from an empty index range and no revision is read.
pub(crate) const NEXT_KEYS_SQL: &str = "SELECT c.key_id FROM catalog.changesets c \
      WHERE c.key_id > $1 \
        AND EXISTS (SELECT 1 FROM catalog.revisions r \
                     WHERE r.changeset_id = c.id AND r.user_id IS NULL) \
      GROUP BY c.key_id ORDER BY c.key_id LIMIT $2";

/// The statement behind [`set_batch`]: `$1` the key id, `$2` the user, `$3`
/// the batch size, `$4` the earliest revision time (or null). The inner
/// select reads the same partial index. The primary key picks the rows, and
/// `user_id IS NULL` is checked again by the outer statement, so a publish
/// that set a person since is never overwritten.
pub(crate) const SET_BATCH_SQL: &str = "UPDATE catalog.revisions r SET user_id = $2 \
      WHERE r.user_id IS NULL \
        AND (r.catalog_id, r.path, r.revision) IN ( \
            SELECT v.catalog_id, v.path, v.revision \
              FROM catalog.revisions v \
              JOIN catalog.changesets c ON c.id = v.changeset_id \
             WHERE c.key_id = $1 AND v.user_id IS NULL \
               AND ($4::timestamptz IS NULL OR v.created_at >= $4) LIMIT $3)";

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
        let keys = sqlx::query_scalar(NEXT_KEYS_SQL)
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
/// that have none and were made at or after `owner.not_before`, in one short transaction.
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
    owner: &Owner,
    rows: i64,
    limits: Limits,
) -> Result<u64, OkfError> {
    backstop(limits, async {
        let mut tx = store_tx(db, limits.wait).await?;
        let done = sqlx::query(SET_BATCH_SQL)
            .bind(key_id)
            .bind(&owner.user_id)
            .bind(rows)
            .bind(owner.not_before)
            .execute(&mut *tx)
            .await?
            .rows_affected();
        tx.commit().await.map_err(|error| db.classify(error))?;
        Ok(done)
    })
    .await
}

/// The user a key id names, and the earliest revision they may be credited.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Owner {
    /// `users.id`.
    user_id: String,
    /// `None` for a key (a key row is deleted with its user, so it cannot be
    /// reused); for a console session, the user's `created_at`: an earlier
    /// revision was made under the name by someone who no longer exists.
    ///
    /// This guard is enough only because a user's name never changes. If
    /// renaming users is ever added, a name no longer says who held it when
    /// a revision was made (a user renamed away and another given the old
    /// name would pass the check), so this guard must be revisited, for
    /// example by recording the user's id in the session's changeset.
    not_before: Option<DateTime<Utc>>,
}

/// Resolves `keys` against the account database, under the backstop: a key
/// id through `api_keys`, a `session:<name>` id through `users` by name.
/// Ids that resolve to nothing are absent from the answer.
///
/// # Errors
/// [`OkfError::Database`] or `Busy`.
#[tracing::instrument(level = "debug", skip_all)]
async fn resolve(
    accounts: &AccountDb,
    keys: &[String],
    limits: Limits,
) -> Result<HashMap<String, Owner>, OkfError> {
    backstop(limits, async {
        let mut found: HashMap<String, Owner> = sqlx::query_as::<_, (String, String)>(
            "SELECT id, user_id FROM api_keys WHERE id = ANY($1) AND user_id IS NOT NULL",
        )
        .bind(keys)
        .fetch_all(accounts.executor())
        .await?
        .into_iter()
        .map(|(key, user_id)| {
            (
                key,
                Owner {
                    user_id,
                    not_before: None,
                },
            )
        })
        .collect();
        let names: Vec<&str> = keys
            .iter()
            .filter_map(|key| key.strip_prefix(crate::auth::SESSION_KEY_PREFIX))
            .collect();
        if !names.is_empty() {
            let users: Vec<(String, String, DateTime<Utc>)> =
                sqlx::query_as("SELECT name, id, created_at FROM users WHERE name = ANY($1)")
                    .bind(&names)
                    .fetch_all(accounts.executor())
                    .await?;
            found.extend(users.into_iter().map(|(name, user_id, created)| {
                (
                    format!("{}{name}", crate::auth::SESSION_KEY_PREFIX),
                    Owner {
                        user_id,
                        not_before: Some(created),
                    },
                )
            }));
        }
        Ok(found)
    })
    .await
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
        for (key_id, owner) in &users {
            loop {
                let done = set_batch(db, key_id, owner, batch.rows, limits).await?;
                report.updated += done;
                report.batches += u64::from(done > 0);
                // `try_from`: `rows` is positive, so a short batch means
                // the key has no more unset revisions.
                if i64::try_from(done).is_ok_and(|done| done < batch.rows) {
                    break;
                }
            }
        }
        if i64::try_from(keys.len()).map_or(true, |len| len < batch.keys) {
            return Ok(report);
        }
    }
}
