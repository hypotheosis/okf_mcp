//! Rows from before migration 0009 that no admin has assigned yet: keys and
//! grants with no user, sign-in codes with no user, catalogs with no owner.
//! Every create path requires a user or owner, so only legacy rows show up.

use sqlx::PgPool;

use crate::error::OkfError;
use crate::store::keys::{self, KeyRecord};
use crate::store::oauth::codes::{self, SignInCodeRecord};

/// Everything still unassigned.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Unassigned {
    /// Keys and grants with no user, live and revoked, in `keys::list` order.
    pub keys: Vec<KeyRecord>,
    /// Sign-in codes with no user, in `codes::list` order.
    pub codes: Vec<SignInCodeRecord>,
    /// Catalogs with no owner, by name.
    pub catalogs: Vec<String>,
}

impl Unassigned {
    /// Whether nothing is left to assign (the gate for the `NOT NULL`
    /// follow-up).
    ///
    /// # Returns
    /// `true` when every list is empty.
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(
            uninstrumented_fn,
            reason = "trivial accessor or conversion: maps a value, no I/O"
        )
    )]
    pub fn is_empty(&self) -> bool {
        self.keys.is_empty() && self.codes.is_empty() && self.catalogs.is_empty()
    }
}

/// Every unassigned row.
///
/// # Arguments
/// * `pool` - the database.
///
/// # Returns
/// The unassigned keys and grants, codes and catalogs.
///
/// # Errors
/// [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "unassigned.list"))]
pub async fn list(pool: &PgPool) -> Result<Unassigned, OkfError> {
    // Each listing has its own `user_id IS NULL` statement over the shared
    // key and code SELECT (issue #1249), so the partial indexes
    // `api_keys_unassigned` and `sign_in_codes_unassigned` answer it and the
    // read costs the unassigned rows, not every key and code. No cap or
    // paging, because the set is finite. No create path gives a key or code
    // no user: the only unassigned rows are those from before migration 0009
    // and the grants made by redeeming a live legacy unassigned code, which
    // inherits the code's `NULL` user (`codes::redeem`), at most one per such
    // code. A code redeems once and only until it expires or is revoked, and
    // none can be made, so the set cannot grow past the legacy keys plus the
    // legacy codes. Deleting a user deletes its rows (`ON DELETE CASCADE`,
    // migration 0013) and assigning one removes the row from the set.
    let keys = keys::list_unassigned(pool).await?;
    let codes = codes::list_unassigned(pool).await?;
    let catalogs =
        sqlx::query_scalar("SELECT name FROM catalogs WHERE owner_team_id IS NULL ORDER BY name")
            .fetch_all(pool)
            .await?;
    Ok(Unassigned {
        keys,
        codes,
        catalogs,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{DateTime, TimeDelta, TimeZone, Utc};

    use crate::db::{test_db, TEST_TEAM, TEST_USER};
    use crate::store::catalogs;
    use crate::store::keys::{insert_legacy_test_key, Access, Grants, NewKey};
    use crate::store::oauth::codes::NewSignInCode;

    fn now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 11, 11, 12, 0, 0).unwrap()
    }

    fn code(name: &str) -> NewSignInCode<'_> {
        NewSignInCode {
            name,
            access: Access::Read,
            grants: Grants::All,
            default_catalog: None,
            actor: "",
            expires_at: now() + TimeDelta::hours(1),
            user: TEST_USER,
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn unassigned_lists_exactly_the_rows_with_no_user_or_owner() {
        // Arrange: one legacy and one owned row of each kind.
        let db = test_db().await;
        insert_legacy_test_key(&db.pool, "legacy", Access::Read, "legacy", now()).await;
        let owned = NewKey {
            name: "owned",
            access: Access::Read,
            maintenance_report: false,
            grants: Grants::All,
            default_catalog: None,
            actor: "owned",
            user: TEST_USER,
            self_issued: false,
            expires_at: None,
            levels: &[],
        };
        keys::create(
            &db.pool,
            &owned,
            &crate::store::audit::AuditActor::cli(),
            now(),
        )
        .await
        .unwrap();
        let legacy_code = codes::create(
            &db.pool,
            &code("old"),
            &crate::store::audit::AuditActor::cli(),
            now(),
        )
        .await
        .unwrap();
        sqlx::query("UPDATE sign_in_codes SET user_id = NULL WHERE id = $1")
            .bind(&legacy_code.id)
            .execute(&db.pool)
            .await
            .unwrap();
        codes::create(
            &db.pool,
            &code("new"),
            &crate::store::audit::AuditActor::cli(),
            now(),
        )
        .await
        .unwrap();
        sqlx::query("INSERT INTO catalogs (name, created_at) VALUES ('orphan', now())")
            .execute(&db.pool)
            .await
            .unwrap();
        catalogs::create(
            &db.pool,
            &crate::store::catalogs::NewCatalog {
                name: "owned",
                display_name: &crate::labels::DisplayName::default(),
                description: "",
                owner_team: TEST_TEAM,
            },
            &crate::store::audit::AuditActor::cli(),
            now(),
        )
        .await
        .unwrap();

        let found = list(&db.pool).await.unwrap();

        let key_ids: Vec<&str> = found.keys.iter().map(|key| key.id.as_str()).collect();
        assert_eq!(key_ids, ["legacy"]);
        let code_ids: Vec<&str> = found.codes.iter().map(|code| code.id.as_str()).collect();
        assert_eq!(code_ids, [legacy_code.id.as_str()]);
        assert_eq!(found.catalogs, ["orphan"]);
        assert!(!found.is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_fresh_database_has_nothing_unassigned() {
        let db = test_db().await;

        let found = list(&db.pool).await.unwrap();

        assert!(found.is_empty(), "{found:?}");
    }

    /// Inserts `count` assigned keys and codes (of [`TEST_USER`]) straight
    /// into the tables, then analyzes them.
    async fn bulk_assigned(pool: &sqlx::PgPool, count: i32) {
        sqlx::query(
            "INSERT INTO api_keys (name, sha256, access, all_catalogs, actor, created_at, user_id) \
             SELECT 'bulk' || n, decode(md5(n::text) || md5('k' || n::text), 'hex'), 'read', true, 'a', \
                    timestamptz '2026-01-01 00:00:00+00' + n * interval '1 second', \
                    (SELECT id FROM users WHERE name = $2) \
             FROM generate_series(1, $1) AS n",
        )
        .bind(count)
        .bind(TEST_USER)
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO sign_in_codes (name, sha256, access, all_catalogs, actor, created_at, \
                                        expires_at, user_id) \
             SELECT 'bulk', decode(md5(n::text) || md5('c' || n::text), 'hex'), 'read', true, 'a', \
                    timestamptz '2026-01-01 00:00:00+00' + n * interval '1 second', \
                    now() + interval '1 hour', (SELECT id FROM users WHERE name = $2) \
             FROM generate_series(1, $1) AS n",
        )
        .bind(count)
        .bind(TEST_USER)
        .execute(pool)
        .await
        .unwrap();
        for table in ["api_keys", "sign_in_codes"] {
            sqlx::query(sqlx::AssertSqlSafe(format!("ANALYZE {table}")))
                .execute(pool)
                .await
                .unwrap();
        }
    }

    /// `EXPLAIN ANALYZE` of `sql`, which binds nothing.
    async fn plan_of(pool: &sqlx::PgPool, sql: &str) -> String {
        // `AssertSqlSafe`: the text is one of this crate's constants.
        let explain = sqlx::AssertSqlSafe(format!(
            "EXPLAIN (ANALYZE, BUFFERS, COSTS OFF, TIMING OFF) {sql}"
        ));
        sqlx::query_scalar::<_, String>(explain)
            .fetch_all(pool)
            .await
            .unwrap()
            .join("\n")
    }

    /// Issue #1249: with 100,000 assigned keys and codes, the unassigned
    /// statements read their partial indexes, not the tables.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_unassigned_reads_use_their_partial_indexes_not_a_scan_of_every_row() {
        // Arrange: 100,000 assigned rows of each kind and 2 legacy keys and
        // 2 legacy codes (one revoked, one expired).
        let db = test_db().await;
        bulk_assigned(&db.pool, 100_000).await;
        insert_legacy_test_key(&db.pool, "legacy-a", Access::Read, "a", now()).await;
        insert_legacy_test_key(&db.pool, "legacy-b", Access::Read, "b", now()).await;
        sqlx::query(
            "INSERT INTO sign_in_codes (name, sha256, access, all_catalogs, actor, created_at, \
                                        expires_at, revoked_at) \
             SELECT 'legacy' || n, decode(md5('l' || n::text) || md5(n::text), 'hex'), 'read', \
                    true, 'a', timestamptz '2025-01-01 00:00:00+00', \
                    timestamptz '2025-01-02 00:00:00+00', \
                    CASE WHEN n = 1 THEN timestamptz '2025-01-01 12:00:00+00' END \
             FROM generate_series(1, 2) AS n",
        )
        .execute(&db.pool)
        .await
        .unwrap();
        for table in ["api_keys", "sign_in_codes"] {
            sqlx::query(sqlx::AssertSqlSafe(format!("ANALYZE {table}")))
                .execute(&db.pool)
                .await
                .unwrap();
        }

        // Act
        let keys_plan = plan_of(&db.pool, keys::UNASSIGNED_SQL).await;
        let codes_plan = plan_of(&db.pool, codes::UNASSIGNED_SQL).await;
        let found = list(&db.pool).await.unwrap();

        // Assert
        assert_eq!(found.keys.len(), 2);
        assert_eq!(found.codes.len(), 2);
        for (plan, table, index) in [
            (&keys_plan, "api_keys", "api_keys_unassigned"),
            (&codes_plan, "sign_in_codes", "sign_in_codes_unassigned"),
        ] {
            assert!(plan.contains(index), "{plan}");
            assert!(!plan.contains(&format!("Seq Scan on {table}")), "{plan}");
            assert!(!plan.contains("Rows Removed by Filter"), "{plan}");
        }
    }

    /// Issue #1249: the unassigned lists keep what `keys::list` and
    /// `codes::list` showed for them: every state (revoked, expired,
    /// redeemed), their order, and nothing assigned.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_unassigned_lists_show_every_state_in_the_order_of_the_full_lists() {
        // Arrange: legacy keys (one revoked) and legacy codes (one revoked,
        // one expired, one redeemed) among assigned rows.
        let db = test_db().await;
        insert_legacy_test_key(&db.pool, "legacy-b", Access::Read, "b", now()).await;
        insert_legacy_test_key(&db.pool, "legacy-a", Access::Write, "a", now()).await;
        sqlx::query("UPDATE api_keys SET revoked_at = now() WHERE id = 'legacy-b'")
            .execute(&db.pool)
            .await
            .unwrap();
        for name in ["old", "revoked", "expired", "redeemed", "assigned"] {
            let created = codes::create(
                &db.pool,
                &code(name),
                &crate::store::audit::AuditActor::cli(),
                now(),
            )
            .await
            .unwrap();
            if name != "assigned" {
                sqlx::query("UPDATE sign_in_codes SET user_id = NULL WHERE id = $1")
                    .bind(&created.id)
                    .execute(&db.pool)
                    .await
                    .unwrap();
            }
            match name {
                "revoked" => {
                    sqlx::query("UPDATE sign_in_codes SET revoked_at = now() WHERE id = $1")
                        .bind(&created.id)
                        .execute(&db.pool)
                        .await
                        .unwrap();
                }
                "redeemed" => {
                    sqlx::query("UPDATE sign_in_codes SET redeemed_at = now() WHERE id = $1")
                        .bind(&created.id)
                        .execute(&db.pool)
                        .await
                        .unwrap();
                }
                "expired" => {
                    sqlx::query(
                        "UPDATE sign_in_codes SET expires_at = created_at + interval '1 second' \
                         WHERE id = $1",
                    )
                    .bind(&created.id)
                    .execute(&db.pool)
                    .await
                    .unwrap();
                }
                _ => {}
            }
        }

        // Act
        let found = list(&db.pool).await.unwrap();

        // Assert: exactly the full lists' unassigned rows, in their order.
        let expected_keys: Vec<_> = keys::list(&db.pool)
            .await
            .unwrap()
            .into_iter()
            .filter(|key| key.user.is_none())
            .collect();
        let expected_codes: Vec<_> = codes::list(&db.pool)
            .await
            .unwrap()
            .into_iter()
            .filter(|code| code.user.is_none())
            .collect();
        assert_eq!(found.keys, expected_keys);
        assert_eq!(found.codes, expected_codes);
        assert_eq!(found.keys.len(), 2);
        assert!(found.keys.iter().any(|key| key.revoked_at.is_some()));
        assert_eq!(found.codes.len(), 4);
        assert!(found.codes.iter().any(|code| code.redeemed_at.is_some()));
        assert!(found.codes.iter().all(|code| code.name != "assigned"));
        assert!(found.codes.iter().any(|code| code.revoked_at.is_some()));
    }
}
