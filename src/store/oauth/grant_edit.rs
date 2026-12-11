//! A user changes the catalogs and levels of one of their own OAuth grants
//! after it is made (issue #267), so they need not sign out and in again.
//!
//! The rules:
//! - A **self-issued** grant (`self_issued = true`, made by consent) may gain
//!   and lose catalogs and have any level set, each level within the user's
//!   ceiling, which is read fresh in the edit's own transaction, as consent
//!   reads it ([`super::grants::create_self_issued`]).
//! - A grant redeemed from an **admin-minted sign-in code** (`self_issued =
//!   false`) is uncapped by the ceiling, so the user may only narrow it:
//!   remove catalogs or lower a level, never add a catalog or raise a level.
//!   A widening is refused as [`OkfError::Refused`] (409), naming why.
//! - The edit applies to the grant's existing tokens: it sends the grant's
//!   credential invalidation, so the next request of every token of the
//!   grant resolves the new reach (`Credentials::invalidate`).
//!
//! **Lock order** (`tools/agentic/lessons.md`): the user rows (the grant's
//! owner `FOR SHARE`, the actor, and the people behind each catalog's owner
//! team, `audit::lock_credential_people`), then the grant row `FOR UPDATE`
//! (which conflicts with `tokens::lock_grant`'s `FOR SHARE`, so an edit waits
//! for a token use that is in flight, and the use waits for the edit), then
//! the catalogs (the foreign key's `FOR KEY SHARE` on an added one), then the
//! remembered consent of the grant's user and client (`consents`, issue
//! #1521), then the `server_state` row (`invalidate`). The admin routes for a grant's catalogs
//! (`keys::grant_by_id`, `keys::ungrant_by_id`) take the same locks in the
//! same order through the same function.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use sqlx::PgConnection;
use sqlx::PgPool;

use crate::error::OkfError;
use crate::invalidate::{invalidate, Invalidation};
use crate::store::audit::{self, Action, AuditActor, Entry, People, RowLock, Target};
use crate::store::ceiling::{self, within_ceiling};
use crate::store::decode_column;
use crate::store::keys::{catalog_ids, Access};
use crate::store::oauth::consents::{self, Forgotten};

/// The grant row as read under its lock.
#[derive(Debug, sqlx::FromRow)]
struct GrantState {
    /// The owner's `users.id`.
    user_id: Option<String>,
    /// Whether it is revoked.
    revoked: bool,
    /// Made by consent, so capped by the owner's ceiling.
    self_issued: bool,
    /// Granted every catalog (a code can mint one; consent never does).
    all_catalogs: bool,
    /// Its default catalog's id.
    default_catalog_id: Option<i64>,
}

/// A grant's catalogs with the level it has on each (its row's own, else the
/// grant's `access`), by catalog name.
///
/// # Arguments
/// * `conn` - the edit's transaction.
/// * `grant_id` - the grant.
///
/// # Returns
/// Catalog name to level.
///
/// # Errors
/// [`OkfError::Database`], also for a level that is not a known spelling.
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "grant_edit.current_levels"))]
pub(crate) async fn current_levels(
    conn: &mut PgConnection,
    grant_id: &str,
) -> Result<BTreeMap<String, Access>, OkfError> {
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT c.name, COALESCE(g.access, k.access) FROM api_keys k \
         JOIN key_catalogs g ON g.key_id = k.id \
         JOIN catalogs c ON c.id = g.catalog_id WHERE k.id = $1 ORDER BY c.name",
    )
    .bind(grant_id)
    .fetch_all(&mut *conn)
    .await?;
    rows.into_iter()
        .map(|(catalog, level)| {
            Ok((
                catalog,
                decode_column(Access::parse(&level), "key_catalogs.access")?,
            ))
        })
        .collect()
}

/// Refuses an edit that widens a grant: a catalog it does not reach, or a
/// level above the one it has now.
///
/// # Arguments
/// * `current` - the grant's catalogs and levels now.
/// * `requested` - what the edit asks for.
///
/// # Errors
/// [`OkfError::Refused`] naming the first catalog (in name order) that the
/// edit would add or raise.
#[tracing::instrument(level = "debug", skip_all)]
fn narrowing_only(
    current: &BTreeMap<String, Access>,
    requested: &BTreeMap<String, Access>,
) -> Result<(), OkfError> {
    for (catalog, &wanted) in requested {
        match current.get(catalog) {
            Some(&now) if wanted <= now => {}
            Some(&now) => {
                return Err(OkfError::Refused {
                    reason: format!(
                        "this grant came from an admin-minted sign-in code and can only be \
                         narrowed: it has {} on {catalog}, so it cannot be raised to {}",
                        now.as_str(),
                        wanted.as_str()
                    ),
                })
            }
            None => {
                return Err(OkfError::Refused {
                    reason: format!(
                        "this grant came from an admin-minted sign-in code and can only be \
                         narrowed: it does not reach {catalog}, so it cannot be added"
                    ),
                })
            }
        }
    }
    Ok(())
}

/// A catalog map as the audit entry shows it: one `{catalog, access}` object
/// per catalog, in name order.
///
/// # Arguments
/// * `levels` - catalog name to level.
///
/// # Returns
/// A JSON array.
#[tracing::instrument(level = "trace", skip_all)]
pub(crate) fn levels_json(levels: &BTreeMap<String, Access>) -> serde_json::Value {
    levels
        .iter()
        .map(|(catalog, access)| serde_json::json!({"catalog": catalog, "access": access.as_str()}))
        .collect()
}

/// Replaces the catalogs and levels of the signed-in user's own OAuth grant,
/// in one transaction, and tells every replica to reload the grant.
///
/// The grant's own `access` becomes the highest of the new levels, as at
/// consent. A default catalog that is no longer granted is cleared. Asking
/// for what the grant already has changes and records nothing (it still
/// passes every check).
///
/// # Arguments
/// * `pool` - the database.
/// * `grant_id` - the grant (`api_keys.id`).
/// * `user_id` - the signed-in user; the grant must belong to them.
/// * `levels` - the catalogs the grant is to reach and the level on each.
/// * `audit` - who edits (the user's console session).
/// * `now` - the server clock.
///
/// # Returns
/// `true` when the grant changed, `false` when it already was as asked.
///
/// # Errors
/// [`OkfError::NotFound`] (`me/grants/<id>`) for an unknown id, a key, or a
/// grant of another user, worded alike; [`OkfError::Refused`] for no
/// catalog, an `admin` level, a revoked or all-catalogs grant, a widening
/// of a grant that is not self-issued, or a grant that changed while its
/// rows were being locked (retry); [`OkfError::LimitExceeded`] (`ceiling`)
/// for a self-issued grant asked above the user's ceiling now;
/// [`OkfError::CatalogNotSelected`] for a catalog deleted meanwhile;
/// [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "grant_edit.set_own_catalogs"))]
pub async fn set_own_catalogs(
    pool: &PgPool,
    grant_id: &str,
    user_id: &str,
    levels: &BTreeMap<String, Access>,
    audit: &AuditActor,
    now: DateTime<Utc>,
) -> Result<bool, OkfError> {
    audit::restart_on_owner_move(|| {
        set_own_catalogs_once(pool, grant_id, user_id, levels, audit, now)
    })
    .await
}

/// One attempt of [`set_own_catalogs`]: [`audit::restart_on_owner_move`] runs it again
/// when the catalog changed owner after its people were locked (issue #1273).
#[tracing::instrument(level = "trace", skip_all, fields(db.system.name = "postgresql", db.operation.name = "grant_edit.set_own_catalogs_once"))]
async fn set_own_catalogs_once(
    pool: &PgPool,
    grant_id: &str,
    user_id: &str,
    levels: &BTreeMap<String, Access>,
    audit: &AuditActor,
    now: DateTime<Utc>,
) -> Result<bool, OkfError> {
    // The same answer for an unknown grant, a key and another user's grant,
    // so a grant's existence is never revealed.
    let not_found = || OkfError::NotFound {
        path: format!("me/grants/{grant_id}"),
    };
    if levels.is_empty() {
        return Err(OkfError::Refused {
            reason: "a grant keeps at least one catalog; revoke it to remove them all".to_string(),
        });
    }
    if levels.values().any(|&access| access == Access::Admin) {
        return Err(OkfError::Refused {
            reason: "a grant's level on a catalog is read or write, never admin".to_string(),
        });
    }
    // Postgres refuses a NUL, which no id has.
    if grant_id.contains('\0') {
        return Err(not_found());
    }
    // Dropping `tx` without `commit` (every early return below) rolls back.
    let mut tx = pool.begin().await?;
    // Read without a lock, to name the user row to lock first.
    let owner: Option<(Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT k.user_id, u.name FROM api_keys k LEFT JOIN users u ON u.id = k.user_id \
         WHERE k.id = $1 AND k.kind = 'oauth'",
    )
    .bind(grant_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((Some(owner_id), Some(owner_name))) = owner else {
        return Err(not_found());
    };
    if owner_id != user_id {
        return Err(not_found());
    }
    let names: Vec<&str> = levels.keys().map(String::as_str).collect();
    // The user rows, then the grant row `FOR UPDATE`, rechecking the owner
    // and the catalogs under it. A user deleted meanwhile is "unknown".
    audit::lock_credential_people(
        &mut tx,
        audit,
        grant_id,
        false,
        &People {
            target: Some((&owner_name, RowLock::Share)),
            catalogs: &names,
            ..Default::default()
        },
    )
    .await
    .map_err(|error| match error {
        OkfError::UnknownName { .. } => not_found(),
        other => other,
    })?;
    // Under the grant's lock: what it is now, which no other writer can
    // change until this commits.
    let state: Option<GrantState> = sqlx::query_as(
        "SELECT user_id, revoked_at IS NOT NULL AS revoked, self_issued, all_catalogs, \
                default_catalog_id FROM api_keys WHERE id = $1 AND kind = 'oauth'",
    )
    .bind(grant_id)
    .fetch_optional(&mut *tx)
    .await?;
    let state = state
        .filter(|state| state.user_id.as_deref() == Some(user_id))
        .ok_or_else(not_found)?;
    if state.revoked {
        return Err(OkfError::Refused {
            reason: "this grant is revoked".to_string(),
        });
    }
    if state.all_catalogs {
        return Err(OkfError::Refused {
            reason: "this grant reaches every catalog, so it has no catalogs to edit; \
                     revoke it and sign in again for a narrower one"
                .to_string(),
        });
    }
    let before = current_levels(&mut tx, grant_id).await?;
    if state.self_issued {
        // The ceiling on the requested catalogs only (issue #728), read in
        // this transaction under the user's lock, as consent does.
        let requested: Vec<String> = levels.keys().cloned().collect();
        let ceiling = ceiling::ceiling_in(&mut tx, user_id, &requested).await?;
        within_ceiling(levels, &ceiling)?;
    } else {
        narrowing_only(&before, levels)?;
    }
    if before == *levels {
        return Ok(false);
    }
    let requested: Vec<String> = levels.keys().cloned().collect();
    let ids = catalog_ids(&mut tx, &requested).await?;
    // The same order as `ids`: both iterate in key order.
    let spelled: Vec<&'static str> = levels.values().map(|access| access.as_str()).collect();
    // `max` is `None` only for no catalogs, which was refused above.
    let access = levels.values().copied().max().unwrap_or(Access::Read);
    let default_cleared = state
        .default_catalog_id
        .is_some_and(|default| !ids.contains(&default));
    let mut teams = audit::key_teams(&mut tx, grant_id).await?;
    sqlx::query("DELETE FROM key_catalogs WHERE key_id = $1 AND NOT (catalog_id = ANY($2))")
        .bind(grant_id)
        .bind(&ids)
        .execute(&mut *tx)
        .await?;
    // Two arrays unnested side by side give one row per catalog with its
    // level, like `zip` in Python.
    sqlx::query(
        "INSERT INTO key_catalogs (key_id, catalog_id, access) \
         SELECT $1, chosen.id, chosen.access \
         FROM unnest($2::bigint[], $3::text[]) AS chosen (id, access) \
         ON CONFLICT (key_id, catalog_id) DO UPDATE SET access = EXCLUDED.access",
    )
    .bind(grant_id)
    .bind(&ids)
    .bind(&spelled)
    .execute(&mut *tx)
    .await?;
    // `CASE` without `ELSE` is NULL: the default goes with its catalog.
    sqlx::query(
        "UPDATE api_keys SET access = $2, \
         default_catalog_id = CASE WHEN default_catalog_id = ANY($3) \
                                   THEN default_catalog_id END \
         WHERE id = $1",
    )
    .bind(grant_id)
    .bind(access.as_str())
    .bind(&ids)
    .execute(&mut *tx)
    .await?;
    // The entry belongs to the owner teams of the catalogs the grant had and
    // has: the ones that lost it and the ones that gained it both see it.
    teams.extend(audit::key_teams(&mut tx, grant_id).await?);
    teams.sort_unstable();
    teams.dedup();
    let mut details = serde_json::json!({
        "before": levels_json(&before),
        "after": levels_json(levels),
    });
    if default_cleared {
        details["default_catalog_cleared"] = serde_json::Value::Bool(true);
    }
    audit::record(
        &mut tx,
        audit,
        &Entry {
            action: Action::KeyCatalogsChanged,
            target: Target::Grant(grant_id),
            person: Some(user_id),
            teams: &teams,
            details,
        },
        now,
    )
    .await?;
    // An edit says "not that much" (or "more"): the client asks again
    // instead of being let back in with what the page once offered
    // (issue #1521).
    consents::forget_for_grant(&mut tx, grant_id, Forgotten::GrantEdited, audit, now).await?;
    invalidate(&mut *tx, &[Invalidation::credential(grant_id)]).await?;
    tx.commit().await?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::narrowing_only;
    use crate::error::OkfError;
    use crate::store::keys::Access;

    fn levels(entries: &[(&str, Access)]) -> BTreeMap<String, Access> {
        entries
            .iter()
            .map(|(catalog, access)| (catalog.to_string(), *access))
            .collect()
    }

    #[test]
    fn narrowing_removes_and_lowers_but_never_adds_or_raises() {
        let current = levels(&[("main", Access::Write), ("other", Access::Read)]);

        assert!(narrowing_only(&current, &levels(&[("main", Access::Read)])).is_ok());
        assert!(narrowing_only(&current, &current).is_ok());
        let raised = narrowing_only(&current, &levels(&[("other", Access::Write)]));
        let added = narrowing_only(&current, &levels(&[("third", Access::Read)]));
        for (refused, needle) in [(raised, "other"), (added, "third")] {
            match refused {
                Err(OkfError::Refused { reason }) => {
                    assert!(reason.contains(needle), "{reason}");
                    assert!(reason.contains("narrowed"), "{reason}");
                }
                other => panic!("expected a refusal, got {other:?}"),
            }
        }
    }
}
