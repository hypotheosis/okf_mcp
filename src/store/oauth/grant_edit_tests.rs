//! `grant_edit::set_own_catalogs` (issue #267): the rules for a user editing
//! their own grant, the audit entry, and the lock protocol against a token
//! use in flight. Each test has an isolated database.
use std::collections::BTreeMap;
use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use sqlx::{PgConnection, PgPool};

use super::grant_edit::set_own_catalogs;
use crate::db::pg_support::TestDb;
use crate::db::{test_db, TEST_TEAM, TEST_USER};
use crate::error::OkfError;
use crate::store::audit::testing::entries;
use crate::store::audit::{AuditActor, Source, Via};
use crate::store::ceiling::{self, NewEntitlement};
use crate::store::keys::{self, Access};
use crate::store::oauth::testing::insert_client;
use crate::store::oauth::tokens::{self, RefreshUse};
use crate::store::{catalogs, users};
use crate::test_locks::expect_row_lock_waiter;

/// How long any wait on a spawned task may take.
const RACE_LIMIT: Duration = Duration::from_secs(30);

fn now() -> DateTime<Utc> {
    "2026-11-18T12:00:00Z".parse().expect("a time")
}

fn levels(entries: &[(&str, Access)]) -> BTreeMap<String, Access> {
    entries
        .iter()
        .map(|(catalog, access)| (catalog.to_string(), *access))
        .collect()
}

/// A database with catalogs `main`, `other` and `hidden` (owned by the test
/// team), user `alice` entitled to `main` at read and to `other` at write
/// (so her ceiling has no `hidden`), and a client.
///
/// # Returns
/// The database, the client's id and alice's id.
async fn world() -> (TestDb, String, String) {
    let db = test_db().await;
    for name in ["main", "other", "hidden"] {
        catalogs::create(
            &db.pool,
            &catalogs::NewCatalog {
                name,
                display_name: &crate::labels::DisplayName::default(),
                description: "",
                owner_team: TEST_TEAM,
            },
            &AuditActor::cli(),
            now(),
        )
        .await
        .expect("create a catalog");
    }
    users::create(
        &db.pool,
        &users::NewUser {
            name: "alice",
            display_name: &crate::labels::DisplayName::default(),
        },
        &AuditActor::cli(),
        now(),
    )
    .await
    .expect("create alice");
    for (catalog, access) in [("main", Access::Read), ("other", Access::Write)] {
        entitle(&db.pool, catalog, access).await;
    }
    let client = insert_client(
        &db.pool,
        "https://client.example.com/client.json",
        "Example",
        now(),
    )
    .await;
    let alice = id_of(&db.pool, "alice").await;
    (db, client, alice)
}

/// Sets alice's entitlement on `catalog`.
async fn entitle(pool: &PgPool, catalog: &str, access: Access) {
    ceiling::entitle(
        pool,
        &NewEntitlement {
            user: "alice",
            catalog,
            access,
        },
        &AuditActor::cli(),
        now(),
    )
    .await
    .expect("entitle alice");
}

async fn id_of(pool: &PgPool, user: &str) -> String {
    sqlx::query_scalar("SELECT id FROM users WHERE name = $1")
        .bind(user)
        .fetch_one(pool)
        .await
        .expect("the user's id")
}

/// Stores a live OAuth grant for `owner` with these levels, shaped as consent
/// (`self_issued`, a level on every row) or a redeemed code (a row's level
/// NULL when it equals the grant's own) makes it.
async fn grant(
    pool: &PgPool,
    client: &str,
    owner: &str,
    self_issued: bool,
    wanted: &[(&str, Access)],
    default: Option<&str>,
) -> String {
    let access = wanted
        .iter()
        .map(|(_, access)| *access)
        .max()
        .expect("a catalog");
    let id: String = sqlx::query_scalar(
        "INSERT INTO api_keys (name, access, all_catalogs, actor, created_at, kind, client_id, \
         user_id, self_issued) \
         VALUES ('laptop', $1, false, 'example-actor', $2, 'oauth', $3, $4, $5) RETURNING id",
    )
    .bind(access.as_str())
    .bind(now())
    .bind(client)
    .bind(owner)
    .bind(self_issued)
    .fetch_one(pool)
    .await
    .expect("insert the grant");
    for (catalog, level) in wanted {
        let stored = (self_issued || *level != access).then(|| level.as_str());
        sqlx::query(
            "INSERT INTO key_catalogs (key_id, catalog_id, access) \
             SELECT $1, id, $3 FROM catalogs WHERE name = $2",
        )
        .bind(&id)
        .bind(catalog)
        .bind(stored)
        .execute(pool)
        .await
        .expect("grant a catalog");
    }
    if let Some(default) = default {
        sqlx::query(
            "UPDATE api_keys SET default_catalog_id = (SELECT id FROM catalogs WHERE name = $2) \
             WHERE id = $1",
        )
        .bind(&id)
        .bind(default)
        .execute(pool)
        .await
        .expect("set the default");
    }
    id
}

/// The grant's catalogs and the level it has on each.
async fn levels_of(pool: &PgPool, id: &str) -> BTreeMap<String, Access> {
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT c.name, COALESCE(g.access, k.access) FROM api_keys k \
         JOIN key_catalogs g ON g.key_id = k.id JOIN catalogs c ON c.id = g.catalog_id \
         WHERE k.id = $1",
    )
    .bind(id)
    .fetch_all(pool)
    .await
    .expect("read the levels");
    rows.into_iter()
        .map(|(catalog, level)| (catalog, Access::parse(&level).expect("a level")))
        .collect()
}

async fn generation(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT admin_generation FROM server_state")
        .fetch_one(pool)
        .await
        .expect("the generation")
}

async fn edit(
    pool: &PgPool,
    grant: &str,
    user: &str,
    wanted: &BTreeMap<String, Access>,
) -> Result<bool, OkfError> {
    set_own_catalogs(pool, grant, user, wanted, &AuditActor::cli(), now()).await
}

async fn backend_pid(conn: &mut PgConnection) -> i32 {
    sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(conn)
        .await
        .expect("read the backend pid")
}

fn refused_with(result: Result<bool, OkfError>, needle: &str) {
    match result {
        Err(OkfError::Refused { reason }) => assert!(reason.contains(needle), "{reason}"),
        other => panic!("expected a refusal naming {needle:?}, got {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_self_issued_grant_gains_loses_and_changes_levels_within_the_ceiling() {
    let (db, client, alice) = world().await;
    let id = grant(
        &db.pool,
        &client,
        &alice,
        true,
        &[("main", Access::Read), ("other", Access::Read)],
        Some("other"),
    )
    .await;
    let before_generation = generation(&db.pool).await;

    // Raise other to write (ceiling write), keep main.
    let changed = edit(
        &db.pool,
        &id,
        &alice,
        &levels(&[("main", Access::Read), ("other", Access::Write)]),
    )
    .await
    .expect("raise within the ceiling");
    assert!(changed);
    assert_eq!(
        levels_of(&db.pool, &id).await,
        levels(&[("main", Access::Read), ("other", Access::Write)])
    );
    let own_access: String = sqlx::query_scalar("SELECT access FROM api_keys WHERE id = $1")
        .bind(&id)
        .fetch_one(&db.pool)
        .await
        .expect("the grant's own access");
    assert_eq!(own_access, "write", "the grant's own level is the highest");
    assert_eq!(generation(&db.pool).await, before_generation + 1);

    // Remove the default catalog: the default goes with it.
    edit(&db.pool, &id, &alice, &levels(&[("main", Access::Read)]))
        .await
        .expect("remove other");
    assert_eq!(
        levels_of(&db.pool, &id).await,
        levels(&[("main", Access::Read)])
    );
    let default: Option<i64> =
        sqlx::query_scalar("SELECT default_catalog_id FROM api_keys WHERE id = $1")
            .bind(&id)
            .fetch_one(&db.pool)
            .await
            .expect("the default");
    assert_eq!(default, None, "the removed default is cleared");

    // Add other back at read.
    edit(
        &db.pool,
        &id,
        &alice,
        &levels(&[("main", Access::Read), ("other", Access::Read)]),
    )
    .await
    .expect("add other");
    assert_eq!(
        levels_of(&db.pool, &id).await,
        levels(&[("main", Access::Read), ("other", Access::Read)])
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_self_issued_grant_above_the_ceiling_is_refused_and_nothing_changes() {
    let (db, client, alice) = world().await;
    let id = grant(
        &db.pool,
        &client,
        &alice,
        true,
        &[("main", Access::Read)],
        None,
    )
    .await;
    let before_generation = generation(&db.pool).await;

    // main is read-only for alice; hidden is outside her ceiling.
    for (wanted, needle) in [
        (levels(&[("main", Access::Write)]), "main"),
        (
            levels(&[("main", Access::Read), ("hidden", Access::Read)]),
            "hidden",
        ),
    ] {
        match edit(&db.pool, &id, &alice, &wanted).await {
            Err(OkfError::LimitExceeded { limit, reason }) => {
                assert_eq!(limit, "ceiling");
                assert!(reason.contains(needle), "{reason}");
            }
            other => panic!("expected a ceiling refusal, got {other:?}"),
        }
    }
    // Admin is never in a ceiling, and never a grant's level.
    refused_with(
        edit(&db.pool, &id, &alice, &levels(&[("main", Access::Admin)])).await,
        "never admin",
    );
    assert_eq!(
        levels_of(&db.pool, &id).await,
        levels(&[("main", Access::Read)])
    );
    assert_eq!(generation(&db.pool).await, before_generation);
    assert!(entries(&db.pool, "key.catalogs_changed").await.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn the_ceiling_is_read_in_the_edits_own_transaction() {
    let (db, client, alice) = world().await;
    let id = grant(
        &db.pool,
        &client,
        &alice,
        true,
        &[("other", Access::Read)],
        None,
    )
    .await;
    let wanted = levels(&[("other", Access::Write)]);
    edit(&db.pool, &id, &alice, &wanted)
        .await
        .expect("within the ceiling now");

    // The ceiling drops (the entitlement is lowered); the next edit sees it,
    // with no cache to refresh first.
    entitle(&db.pool, "other", Access::Read).await;
    match edit(&db.pool, &id, &alice, &wanted).await {
        // Unchanged, but still above the ceiling: refused, as consent would.
        Err(OkfError::LimitExceeded { limit, .. }) => assert_eq!(limit, "ceiling"),
        other => panic!("expected a ceiling refusal, got {other:?}"),
    }
    edit(&db.pool, &id, &alice, &levels(&[("other", Access::Read)]))
        .await
        .expect("lowering to the ceiling is allowed");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_grant_from_an_admin_minted_code_can_only_be_narrowed() {
    let (db, client, alice) = world().await;
    // Minted by an admin: write on main, read on hidden, which alice's
    // ceiling does not reach at all.
    let id = grant(
        &db.pool,
        &client,
        &alice,
        false,
        &[("main", Access::Write), ("hidden", Access::Read)],
        Some("main"),
    )
    .await;

    refused_with(
        edit(
            &db.pool,
            &id,
            &alice,
            &levels(&[("main", Access::Write), ("other", Access::Read)]),
        )
        .await,
        "other",
    );
    refused_with(
        edit(
            &db.pool,
            &id,
            &alice,
            &levels(&[("main", Access::Write), ("hidden", Access::Write)]),
        )
        .await,
        "hidden",
    );
    assert_eq!(
        levels_of(&db.pool, &id).await,
        levels(&[("main", Access::Write), ("hidden", Access::Read)]),
        "a refused widening changes nothing"
    );

    // Narrowing is allowed, though hidden is outside alice's ceiling: the
    // ceiling does not cap this grant, the code does.
    let changed = edit(
        &db.pool,
        &id,
        &alice,
        &levels(&[("main", Access::Read), ("hidden", Access::Read)]),
    )
    .await
    .expect("lower a level");
    assert!(changed);
    edit(&db.pool, &id, &alice, &levels(&[("hidden", Access::Read)]))
        .await
        .expect("remove a catalog");
    assert_eq!(
        levels_of(&db.pool, &id).await,
        levels(&[("hidden", Access::Read)])
    );
    // What is left is the upper bound: main is a catalog it no longer has.
    refused_with(
        edit(
            &db.pool,
            &id,
            &alice,
            &levels(&[("hidden", Access::Read), ("main", Access::Read)]),
        )
        .await,
        "main",
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn another_users_grant_a_key_and_an_unknown_id_answer_alike() {
    let (db, client, alice) = world().await;
    let theirs = grant(
        &db.pool,
        &client,
        &id_of(&db.pool, TEST_USER).await,
        true,
        &[("main", Access::Read)],
        None,
    )
    .await;
    keys::create(
        &db.pool,
        &keys::NewKey {
            name: "a-key",
            access: Access::Read,
            maintenance_report: false,
            grants: keys::Grants::Catalogs(&["main".to_string()]),
            default_catalog: None,
            actor: "a-key",
            user: "alice",
            self_issued: false,
            expires_at: None,
            levels: &[],
        },
        &AuditActor::cli(),
        now(),
    )
    .await
    .expect("create a key");
    let key_id: String = sqlx::query_scalar("SELECT id FROM api_keys WHERE name = 'a-key'")
        .fetch_one(&db.pool)
        .await
        .expect("the key's id");
    let wanted = levels(&[("main", Access::Read)]);

    let mut answers = Vec::new();
    for id in [theirs.as_str(), key_id.as_str(), "no-such-grant"] {
        let error = edit(&db.pool, id, &alice, &wanted)
            .await
            .expect_err("not alice's grant");
        assert!(matches!(error, OkfError::NotFound { .. }), "{error:?}");
        answers.push(error.to_string().replace(id, "<id>"));
    }
    assert!(
        answers.windows(2).all(|pair| pair[0] == pair[1]),
        "{answers:?}"
    );
    assert_eq!(
        levels_of(&db.pool, &theirs).await,
        levels(&[("main", Access::Read)])
    );
    assert!(entries(&db.pool, "key.catalogs_changed").await.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_revoked_empty_or_all_catalogs_edit_is_refused_and_an_unchanged_one_records_nothing() {
    let (db, client, alice) = world().await;
    let id = grant(
        &db.pool,
        &client,
        &alice,
        true,
        &[("main", Access::Read)],
        None,
    )
    .await;
    let same = levels(&[("main", Access::Read)]);
    let before_generation = generation(&db.pool).await;
    assert!(!edit(&db.pool, &id, &alice, &same).await.expect("a no-op"));
    assert_eq!(generation(&db.pool).await, before_generation);
    assert!(entries(&db.pool, "key.catalogs_changed").await.is_empty());

    refused_with(
        edit(&db.pool, &id, &alice, &BTreeMap::new()).await,
        "at least one catalog",
    );

    let every = grant(
        &db.pool,
        &client,
        &alice,
        false,
        &[("main", Access::Read)],
        None,
    )
    .await;
    sqlx::query("DELETE FROM key_catalogs WHERE key_id = $1")
        .bind(&every)
        .execute(&db.pool)
        .await
        .expect("an all-catalogs grant has no rows");
    sqlx::query("UPDATE api_keys SET all_catalogs = true WHERE id = $1")
        .bind(&every)
        .execute(&db.pool)
        .await
        .expect("make it an all-catalogs grant");
    refused_with(edit(&db.pool, &every, &alice, &same).await, "every catalog");

    sqlx::query("UPDATE api_keys SET revoked_at = $2 WHERE id = $1")
        .bind(&id)
        .bind(now())
        .execute(&db.pool)
        .await
        .expect("revoke it");
    refused_with(edit(&db.pool, &id, &alice, &same).await, "revoked");
}

#[tokio::test(flavor = "multi_thread")]
async fn every_edit_records_who_and_the_catalogs_and_levels_before_and_after() {
    let (db, client, alice) = world().await;
    let id = grant(
        &db.pool,
        &client,
        &alice,
        true,
        &[("main", Access::Read), ("other", Access::Write)],
        Some("other"),
    )
    .await;
    let actor = AuditActor {
        source: Source::Console,
        user_id: Some(alice.clone()),
        label: "alice".to_string(),
        via: Via::Session,
        operator: false,
        ..AuditActor::cli()
    };
    set_own_catalogs(
        &db.pool,
        &id,
        &alice,
        &levels(&[("other", Access::Read)]),
        &actor,
        now(),
    )
    .await
    .expect("edit");

    let recorded = entries(&db.pool, "key.catalogs_changed").await;
    assert_eq!(recorded.len(), 1);
    let entry = &recorded[0];
    assert_eq!(entry.target_kind, "grant");
    assert_eq!(entry.target.as_deref(), Some(id.as_str()));
    assert_eq!(entry.actor_person.as_deref(), Some("alice"));
    assert_eq!(entry.person.as_deref(), Some("alice"));
    assert!(!entry.actor_operator);
    assert_eq!(
        entry.details,
        serde_json::json!({
            "before": [{"catalog": "main", "access": "read"},
                       {"catalog": "other", "access": "write"}],
            "after": [{"catalog": "other", "access": "read"}],
        })
    );
}

/// A token use in flight (a refresh rotation holds the grant `FOR SHARE`,
/// then the family and token rows) and an edit of the same grant: the edit
/// queues for the grant row, the rotation mints its successors and commits,
/// and the edit then applies. Nothing is lost on either side and nothing
/// deadlocks.
#[tokio::test(flavor = "multi_thread")]
async fn an_edit_queues_behind_a_token_use_in_flight_and_then_applies() {
    let (db, client, alice) = world().await;
    let id = grant(
        &db.pool,
        &client,
        &alice,
        true,
        &[("main", Access::Read), ("other", Access::Write)],
        None,
    )
    .await;
    let mut conn = db.pool.acquire().await.expect("a connection");
    tokens::insert(
        &mut conn,
        &tokens::NewToken {
            sha256: [1; 32],
            grant_id: &id,
            kind: tokens::TokenKind::Refresh,
            family_id: &id,
            resource: "https://okf.example.com/mcp",
            expires_at: now() + TimeDelta::days(30),
        },
        now() - TimeDelta::hours(1),
    )
    .await
    .expect("store the refresh token");
    drop(conn);

    let mut rotation = db.pool.begin().await.expect("begin");
    let admitted = tokens::use_refresh(&mut rotation, &[1; 32], now(), TimeDelta::zero())
        .await
        .expect("present the token");
    assert!(
        matches!(admitted, RefreshUse::Rotated { .. }),
        "{admitted:?}"
    );

    let pool = db.pool.clone();
    let owner = alice.clone();
    let id_for_edit = id.clone();
    let editing = tokio::spawn(async move {
        edit(
            &pool,
            &id_for_edit,
            &owner,
            &levels(&[("other", Access::Read)]),
        )
        .await
    });
    // Wait until the edit holds the user rows and is queued on the grant.
    expect_row_lock_waiter(&db.pool, backend_pid(&mut rotation).await, "api_keys").await;
    assert_eq!(
        levels_of(&db.pool, &id).await,
        levels(&[("main", Access::Read), ("other", Access::Write)]),
        "the edit has not applied while the rotation holds the grant"
    );

    for (byte, kind, lifetime) in [
        (2_u8, tokens::TokenKind::Access, TimeDelta::hours(1)),
        (3_u8, tokens::TokenKind::Refresh, TimeDelta::days(30)),
    ] {
        tokens::insert(
            &mut rotation,
            &tokens::NewToken {
                sha256: [byte; 32],
                grant_id: &id,
                kind,
                family_id: &id,
                resource: "https://okf.example.com/mcp",
                expires_at: now() + lifetime,
            },
            now(),
        )
        .await
        .expect("mint the successor");
    }
    rotation.commit().await.expect("commit the rotation");

    let changed = tokio::time::timeout(RACE_LIMIT, editing)
        .await
        .expect("the edit finished within 30 s of the rotation's commit")
        .expect("the edit's task")
        .expect("the edit");
    assert!(changed);
    assert_eq!(
        levels_of(&db.pool, &id).await,
        levels(&[("other", Access::Read)])
    );
    let tokens_left: i64 =
        sqlx::query_scalar("SELECT count(*) FROM oauth_tokens WHERE grant_id = $1")
            .bind(&id)
            .fetch_one(&db.pool)
            .await
            .expect("count tokens");
    assert_eq!(tokens_left, 3, "the edit keeps the grant's tokens");
}

/// The admin route's functions take the grant row in the same position: a
/// token use in flight holds the grant `FOR SHARE`, and the admin's catalog
/// grant and removal queue behind it.
#[tokio::test(flavor = "multi_thread")]
async fn the_admin_catalog_functions_queue_behind_a_token_use_in_flight() {
    let (db, client, alice) = world().await;
    let id = grant(
        &db.pool,
        &client,
        &alice,
        false,
        &[("main", Access::Read)],
        None,
    )
    .await;

    for add in [true, false] {
        let mut use_in_flight = db.pool.begin().await.expect("begin");
        assert!(tokens::lock_grant(&mut use_in_flight, &id)
            .await
            .expect("lock the grant"));
        let pool = db.pool.clone();
        let target = id.clone();
        let admin = tokio::spawn(async move {
            if add {
                keys::grant_by_id(&pool, &target, "other", &AuditActor::cli(), now())
                    .await
                    .map(|_| ())
            } else {
                keys::ungrant_by_id(&pool, &target, "main", &AuditActor::cli(), now())
                    .await
                    .map(|_| ())
            }
        });
        expect_row_lock_waiter(&db.pool, backend_pid(&mut use_in_flight).await, "api_keys").await;
        use_in_flight.commit().await.expect("finish the use");
        tokio::time::timeout(RACE_LIMIT, admin)
            .await
            .expect("the admin change finished within 30 s of the use's commit")
            .expect("the admin task")
            .expect("the admin change");
    }
    assert_eq!(
        levels_of(&db.pool, &id).await,
        levels(&[("other", Access::Read)])
    );
}

/// What each reader of the audit log sees of a credential's catalog edit
/// when the credential reaches catalogs of two unrelated teams: an owner
/// never sees the before and after lists, which name the other team's
/// catalogs; an every-catalog admin sees them. The listing and the export
/// are the same view.
mod snapshots_for_owners {
    use super::*;
    use crate::cache::labels::LabelLookup;
    use crate::store::audit::testing::stores_of;
    use crate::store::audit::{self, AuditQuery, AuditRecord, Viewer};
    use crate::store::teams::{self, NewTeam};

    /// A client, user alice, catalog `main` (team `TEST_TEAM`) and catalog
    /// `beta-secret` (team `beta`, an unrelated team), alice entitled to
    /// both at write.
    async fn two_teams() -> (TestDb, String, String) {
        let db = test_db().await;
        teams::create(
            &db.pool,
            &NewTeam {
                name: "beta",
                display_name: &crate::labels::DisplayName::default(),
                owner: TEST_USER,
            },
            &AuditActor::cli(),
            now(),
        )
        .await
        .expect("create the second team");
        for (name, owner_team) in [("main", TEST_TEAM), ("beta-secret", "beta")] {
            catalogs::create(
                &db.pool,
                &catalogs::NewCatalog {
                    name,
                    display_name: &crate::labels::DisplayName::default(),
                    description: "",
                    owner_team,
                },
                &AuditActor::cli(),
                now(),
            )
            .await
            .expect("create a catalog");
        }
        users::create(
            &db.pool,
            &users::NewUser {
                name: "alice",
                display_name: &crate::labels::DisplayName::default(),
            },
            &AuditActor::cli(),
            now(),
        )
        .await
        .expect("create alice");
        for catalog in ["main", "beta-secret"] {
            entitle(&db.pool, catalog, Access::Write).await;
        }
        let client = insert_client(
            &db.pool,
            "https://client.example.com/client.json",
            "Example",
            now(),
        )
        .await;
        let alice = id_of(&db.pool, "alice").await;
        (db, client, alice)
    }

    async fn owner_of(pool: &PgPool, team: &str) -> Viewer {
        let mut conn = pool.acquire().await.expect("a connection");
        let audit_team = audit::team_ref(&mut conn, team).await.expect("team ref");
        let team_id: String = sqlx::query_scalar("SELECT id FROM teams WHERE name = $1")
            .bind(team)
            .fetch_one(pool)
            .await
            .expect("the team's id");
        Viewer::Owner {
            team_id,
            audit_team,
        }
    }

    /// The entries of `action` as `viewer` lists them, and the same as it
    /// exports them (the export's lines parsed back).
    async fn seen(
        pool: &PgPool,
        viewer: &Viewer,
        action: audit::Action,
    ) -> (Vec<AuditRecord>, Vec<serde_json::Value>) {
        let lookup = LabelLookup::new(pool.clone(), 100, Duration::from_secs(60));
        let stores = stores_of(pool);
        let query = AuditQuery {
            action: Some(action),
            until: Some(now() + TimeDelta::seconds(1)),
            ..AuditQuery::default()
        };
        let listed = audit::list(&stores, viewer, &query, &lookup)
            .await
            .expect("list");
        let exported = audit::export_lines(&stores, viewer, &query, &lookup)
            .await
            .expect("export");
        let lines = exported
            .lines()
            .map(|line| serde_json::from_str(line).expect("a JSON line"))
            .collect();
        (listed, lines)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_self_service_edit_hides_the_snapshots_from_owners_and_shows_them_to_admins() {
        let (db, client, alice) = two_teams().await;
        let id = grant(
            &db.pool,
            &client,
            &alice,
            true,
            &[("main", Access::Read), ("beta-secret", Access::Read)],
            None,
        )
        .await;
        edit(&db.pool, &id, &alice, &levels(&[("main", Access::Read)]))
            .await
            .expect("edit");

        let action = audit::Action::KeyCatalogsChanged;
        let (listed, exported) = seen(&db.pool, &Viewer::Admin, action).await;
        assert_eq!(listed.len(), 1);
        for details in [listed[0].details.clone(), exported[0]["details"].clone()] {
            assert_eq!(
                details["before"],
                serde_json::json!([{"catalog": "beta-secret", "access": "read"},
                                   {"catalog": "main", "access": "read"}])
            );
            assert_eq!(
                details["after"],
                serde_json::json!([{"catalog": "main", "access": "read"}])
            );
        }
        for team in [TEST_TEAM, "beta"] {
            let (listed, exported) = seen(&db.pool, &owner_of(&db.pool, team).await, action).await;
            assert_eq!(listed.len(), 1, "{team} reads the entry");
            let text = serde_json::to_string(&(&listed, &exported)).expect("json");
            assert!(
                !text.contains("beta-secret") && !text.contains("main"),
                "{team}: {text}"
            );
            assert!(
                !text.contains("\"before\"") && !text.contains("\"after\""),
                "{text}"
            );
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_admin_grant_and_removal_hide_the_snapshots_from_owners() {
        let (db, client, alice) = two_teams().await;
        let id = grant(
            &db.pool,
            &client,
            &alice,
            false,
            &[("main", Access::Read)],
            None,
        )
        .await;
        keys::grant_by_id(&db.pool, &id, "beta-secret", &AuditActor::cli(), now())
            .await
            .expect("grant");
        keys::ungrant_by_id(&db.pool, &id, "beta-secret", &AuditActor::cli(), now())
            .await
            .expect("ungrant");

        let granted = audit::Action::KeyCatalogGranted;
        let ungranted = audit::Action::KeyCatalogUngranted;
        for action in [granted, ungranted] {
            let (listed, exported) = seen(&db.pool, &Viewer::Admin, action).await;
            assert_eq!(listed.len(), 1);
            assert!(listed[0].details["before"].is_array());
            assert!(exported[0]["details"]["after"].is_array());
            // The entry is scoped to the changed catalog's team, `beta`; the
            // credential's other catalog, `main`, belongs to an unrelated
            // team and is in the snapshots only.
            let (listed, exported) =
                seen(&db.pool, &owner_of(&db.pool, "beta").await, action).await;
            assert_eq!(listed.len(), 1, "beta reads the entry");
            let text = serde_json::to_string(&(&listed, &exported)).expect("json");
            assert!(!text.contains("\"main\""), "{text}");
            assert!(
                !text.contains("\"before\"") && !text.contains("\"after\""),
                "{text}"
            );
            assert_eq!(listed[0].details["catalog"], "beta-secret");
        }
    }
}
