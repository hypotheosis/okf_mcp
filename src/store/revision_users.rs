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
//!   account database, and the store's revisions are updated from that
//!   answer. A key can be given to another user (`keys::set_user`), so a
//!   revision is credited to the key's user only if it was made at or after
//!   the key's last `key.user_assigned` audit entry; a revision made before
//!   the key was assigned to its current user (it had none, or another)
//!   stays null. A key with no such entry has had its user since before the
//!   oldest audit entry kept, so its revisions from that entry on are
//!   credited and older ones stay null (see `Owner::not_before`);
//! * the revisions published from a console session, whose changeset names
//!   `session:<user name>` ([`crate::auth::SESSION_KEY_PREFIX`]) instead of a
//!   key row: the name is looked up in `users` (a name is unique, so it can
//!   match at most one user), and only a user that still exists is used, and
//!   only for revisions made at or after the user's `created_at`. A user
//!   deleted and a new one created under the same name must not inherit the
//!   first one's console edits, so a revision older than the user now
//!   holding the name keeps a null.
//!
//! What `0004` wrote wrongly is not revisited here, because this backfill
//! touches only `user_id IS NULL`: catalog migration `0007` (issue #1242)
//! sets back to null the persons `0004` credited to a key's owner for a
//! revision made before the key was given to that owner. This backfill then
//! leaves them null, since each is older than its key's last assignment.
//!
//! The steady state: once a store is filled, a daily run reads the partial
//! index `revisions_changeset_unset` (catalog migration 0006) for the
//! changesets that still have a revision with no user, and nothing else of
//! `revisions`. Revisions that stay null for good (a key no user owns, a
//! name that matches no user, an edit made before the user now holding the
//! name existed or before the key was given to its current user, one older
//! than the audit log) keep their entries, so their changesets'
//! key ids are resolved again against the account database each day, 200
//! at a time. Per round that is a read of `api_keys`, of the keys'
//! `key.user_assigned` audit entries (through the partial index of accounts
//! migration 0046), of the oldest audit entry, and of `users` for session
//! names, and no write; remembering which ids are permanently unresolvable would need a
//! marker per changeset and is not built. A deleted key is not asked about
//! at all once its store cleanup has cleared `changesets.key_id`.
//!
//! A key id that resolves to nothing (the key or its user was deleted, the
//! name is unknown, or the audit log is empty so the key's history cannot
//! be shown) is left alone: the revision keeps a null `user_id`, and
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
/// the batch size, `$4` the earliest revision time to credit. The inner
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
               AND v.created_at >= $4 LIMIT $3)";

/// The statement behind the assignment lookup in [`resolve`]: `$1` the key
/// ids; for each, the time of its last `key.user_assigned` audit entry. It
/// reads the partial index `audit_entries_key_assigned` (accounts migration
/// 0046), not the whole log.
pub(crate) const ASSIGNED_SQL: &str = "SELECT c.credential_id, max(e.at) FROM audit_entries e \
       JOIN audit_credentials c ON c.id = e.target_credential_ref \
      WHERE e.action = 'key.user_assigned' AND c.credential_id = ANY($1) \
      GROUP BY c.credential_id";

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
            .fetch_all(&mut tx)
            .await?;
        tx.commit().await?;
        Ok(keys)
    })
    .await
}

/// Sets `user_id` on up to `rows` revisions of the changesets of `key_id`
/// that have none and were made at or after `owner.not_before`, in one
/// short transaction.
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
            .execute(&mut tx)
            .await?
            .rows_affected();
        tx.commit().await?;
        Ok(done)
    })
    .await
}

/// The user a key id names, and the earliest revision they may be credited.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Owner {
    /// `users.id`.
    user_id: String,
    /// A revision made before this time is not credited to `user_id`:
    /// whoever held the key or the name then may have been someone else.
    ///
    /// * For a key, the time of its last `key.user_assigned` audit entry
    ///   (`keys::set_user` changes `api_keys.user_id` and records one each
    ///   time), so a revision made before the key was given to its current
    ///   user, whether it had no user or another one, is not credited to
    ///   them. With no such entry the key has had its user since before the
    ///   oldest audit entry still kept (retention prunes oldest first, so an
    ///   assignment missing from the log is older than every entry in it),
    ///   and the bound is that oldest entry's time. A revision older than
    ///   that cannot be attributed, and stays null. If the audit log is
    ///   empty nothing can be shown and the key is not resolved at all.
    /// * For a console session, the user's `created_at`: an earlier revision
    ///   was made under the name by someone who no longer exists.
    ///
    /// The session guard is enough only because a user's name never changes.
    /// If renaming users is ever added, a name no longer says who held it
    /// when a revision was made (a user renamed away and another given the
    /// old name would pass the check), so this guard must be revisited, for
    /// example by recording the user's id in the session's changeset.
    not_before: DateTime<Utc>,
}

/// Resolves `keys` against the account database, under the backstop: a key
/// id through `api_keys` and the audit log's assignments, a `session:<name>`
/// id through `users` by name. Ids that resolve to nothing, or to no
/// provable holder, are absent from the answer. Every read is on the
/// account database, none inside a store transaction.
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
        let held: Vec<(String, String)> = sqlx::query_as(
            "SELECT id, user_id FROM api_keys WHERE id = ANY($1) AND user_id IS NOT NULL",
        )
        .bind(keys)
        .fetch_all(accounts.executor())
        .await?;
        let mut found: HashMap<String, Owner> = HashMap::with_capacity(held.len());
        if !held.is_empty() {
            let ids: Vec<&str> = held.iter().map(|(id, _)| id.as_str()).collect();
            // The last assignment of each key (an index on `target_credential_ref`
            // for these entries: accounts migration 0046).
            let assigned: HashMap<String, DateTime<Utc>> = sqlx::query_as(ASSIGNED_SQL)
                .bind(&ids)
                .fetch_all(accounts.executor())
                .await?
                .into_iter()
                .collect();
            let oldest: Option<DateTime<Utc>> =
                sqlx::query_scalar("SELECT min(at) FROM audit_entries")
                    .fetch_one(accounts.executor())
                    .await?;
            for (key, user_id) in held {
                if let Some(not_before) = assigned.get(&key).copied().or(oldest) {
                    found.insert(
                        key,
                        Owner {
                            user_id,
                            not_before,
                        },
                    );
                }
            }
        }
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
                        not_before: created,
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
