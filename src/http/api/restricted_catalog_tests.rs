//! Route tests for restricted team catalogs (issue #1345): a catalog whose
//! team gives its members no access (`member_access = none`) is reached only
//! through a per-user entitlement. These tests pin who sees, reads and writes
//! such a catalog, what its owners see in the console listing, and the two
//! refusals the issue tightened.

use axum::http::StatusCode;
use serde_json::{json, Value};

use crate::http::api::testing::{
    every_catalog_admin, key_for_existing_user, send, Browser, Payload, MAIN,
};
use crate::mcp::testing::{app_with, context, suspend_catalogs, TestApp, SUSPENDED_TEAM};
use crate::store::keys::Access;

/// One request of a console session.
async fn as_session(
    browser: &mut Browser,
    test: &TestApp,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let payload = body.map_or(Payload::Empty, Payload::Json);
    browser.send(test, method, uri, payload).await.parts()
}

/// The fixture: team `staff` (owner olive; members mia and bob) owns `docs`,
/// created restricted (`member_access = none`), and `shared`, created with
/// the default. mia is entitled to `docs` at read. otto is in no team.
struct World {
    test: TestApp,
    root: String,
}

/// Builds the [`World`].
async fn world() -> World {
    let test = app_with(&[("main", MAIN)], crate::config::Config::default()).await;
    let root = every_catalog_admin(&test).await;
    for user in ["olive", "mia", "bob", "otto"] {
        let (status, body) = send(
            &test,
            "POST",
            "/api/v1/users",
            Some(&root),
            Some(json!({ "name": user })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
    }
    let (status, body) = send(
        &test,
        "POST",
        "/api/v1/teams",
        Some(&root),
        Some(json!({ "name": "staff", "owner": "olive" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    for member in ["mia", "bob"] {
        let (status, body) = send(
            &test,
            "PUT",
            &format!("/api/v1/teams/staff/members/{member}"),
            Some(&root),
            Some(json!({ "role": "member" })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    let world = World { test, root };
    world.create("docs", Some("none")).await;
    world.create("shared", None).await;
    let mut olive = Browser::session_for(&world.test, "olive").await;
    let (status, body) = as_session(
        &mut olive,
        &world.test,
        "PUT",
        "/api/v1/users/mia/entitlements/docs",
        Some(json!({ "access": "read" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    world
}

impl World {
    /// Creates a catalog of team `staff` as the every-catalog admin.
    async fn create(&self, name: &str, member_access: Option<&str>) {
        let mut body = json!({ "name": name, "description": "", "owner": "staff" });
        if let Some(access) = member_access {
            body["member_access"] = json!(access);
        }
        let (status, answer) = send(
            &self.test,
            "POST",
            "/api/v1/catalogs",
            Some(&self.root),
            Some(body),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{answer}");
    }

    /// One request of `user`'s console session.
    async fn as_user(
        &self,
        user: &str,
        method: &str,
        uri: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut browser = Browser::session_for(&self.test, user).await;
        as_session(&mut browser, &self.test, method, uri, body).await
    }

    /// The catalog names and restricted flags `user`'s session lists at `uri`.
    async fn listed(&self, user: &str, uri: &str) -> Vec<(String, bool)> {
        let (status, body) = self.as_user(user, "GET", uri, None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body["catalogs"]
            .as_array()
            .expect("a catalogs array")
            .iter()
            .map(|row| {
                (
                    row["name"].as_str().expect("a name").to_string(),
                    row["restricted"].as_bool().unwrap_or(false),
                )
            })
            .collect()
    }
}

/// Whether `listing` names `docs`, and whether as restricted.
fn docs_in(listing: &[(String, bool)]) -> Option<bool> {
    listing
        .iter()
        .find(|(name, _)| name == "docs")
        .map(|(_, restricted)| *restricted)
}

/// Every content route over `docs`, as `(method, uri)`.
const DOCS_CONTENT: [(&str, &str); 5] = [
    ("GET", "/api/v1/catalogs/docs/tree"),
    ("GET", "/api/v1/catalogs/docs/documents/index.md"),
    ("GET", "/api/v1/catalogs/docs/recent-changes"),
    ("GET", "/api/v1/catalogs/docs/export"),
    ("GET", "/api/v1/search?q=index&catalogs=docs"),
];

#[tokio::test(flavor = "multi_thread")]
async fn only_an_entitled_member_lists_and_reads_a_restricted_catalog() {
    // Arrange
    let world = world().await;

    // Act and assert, user by user.
    // mia (entitled at read): lists it, unmarked, reads it, cannot write.
    let listing = world.listed("mia", "/api/v1/catalogs").await;
    assert_eq!(docs_in(&listing), Some(false), "{listing:?}");
    for (method, uri) in DOCS_CONTENT {
        let (status, body) = world.as_user("mia", method, uri, None).await;
        assert_eq!(status, StatusCode::OK, "mia {uri}: {body}");
    }
    let (status, body) = world
        .as_user("mia", "POST", "/api/v1/catalogs/docs/import", None)
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "read is not write: {body}");

    // bob (a member, no entitlement) and otto (outside): nothing, listed
    // nowhere, and every route answers as for a catalog that does not exist.
    let (_, nothing) = world
        .as_user("bob", "GET", "/api/v1/catalogs/no-such-catalog/tree", None)
        .await;
    for user in ["bob", "otto"] {
        for uri in [
            "/api/v1/catalogs",
            "/api/v1/catalogs?readable=true",
            "/api/v1/catalogs?restricted=true",
        ] {
            let listing = world.listed(user, uri).await;
            assert_eq!(docs_in(&listing), None, "{user} {uri}: {listing:?}");
        }
        for (method, uri) in DOCS_CONTENT {
            let (status, body) = world.as_user(user, method, uri, None).await;
            assert_ne!(status, StatusCode::OK, "{user} {uri}");
            if uri.contains("/catalogs/docs/tree") {
                assert_eq!(status, StatusCode::NOT_FOUND, "{user}: {body}");
                assert_eq!(body["error"], nothing["error"]);
            }
        }
    }
    let (status, _) = world
        .as_user("bob", "GET", "/api/v1/search?q=index", None)
        .await;
    assert_eq!(status, StatusCode::OK);
    let (_, hits) = world
        .as_user("bob", "GET", "/api/v1/search?q=index", None)
        .await;
    assert!(
        !hits.to_string().contains("\"docs\""),
        "a restricted catalog's contents never reach a search of a member without it: {hits}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_owner_sees_a_restricted_catalog_marked_and_content_free_but_cannot_read_it() {
    // Arrange: olive owns the team, is not entitled to `docs`.
    let world = world().await;

    // Act
    let default = world.listed("olive", "/api/v1/catalogs").await;
    let readable = world
        .listed("olive", "/api/v1/catalogs?readable=true")
        .await;
    let managed = world
        .listed("olive", "/api/v1/catalogs?restricted=true")
        .await;
    let (_, body) = world
        .as_user("olive", "GET", "/api/v1/catalogs?restricted=true", None)
        .await;
    let row = body["catalogs"]
        .as_array()
        .and_then(|rows| rows.iter().find(|row| row["name"] == "docs"))
        .expect("the owner lists docs")
        .clone();

    // Assert: only the opt-in listing has it, marked; no content-derived
    // field; and no content route lets the owner in.
    assert_eq!(docs_in(&default), None, "{default:?}");
    assert_eq!(docs_in(&readable), None, "{readable:?}");
    assert_eq!(docs_in(&managed), Some(true), "{managed:?}");
    assert_eq!(
        docs_in(
            &world
                .listed("olive", "/api/v1/catalogs?restricted=true&readable=true")
                .await
        ),
        None
    );
    assert_eq!(row["files"], 0);
    assert_eq!(row["concepts"], 0);
    assert_eq!(row["generation"], 0);
    assert!(
        row.get("last_change").is_none() || row["last_change"].is_null(),
        "{row}"
    );
    for (method, uri) in DOCS_CONTENT {
        let (status, body) = world.as_user("olive", method, uri, None).await;
        assert_ne!(status, StatusCode::OK, "olive {uri}: {body}");
    }
    let (status, _) = world
        .as_user("olive", "POST", "/api/v1/catalogs/docs/import", None)
        .await;
    assert_ne!(status, StatusCode::OK);
    // The controls the marker is for work.
    let (status, body) = world
        .as_user("olive", "GET", "/api/v1/catalogs/docs/entitlements", None)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // A key never gets the opt-in listing's extra rows.
    let key =
        key_for_existing_user(&world.test, "olive", "olive-key", Access::Write, "shared").await;
    let (status, body) = send(
        &world.test,
        "GET",
        "/api/v1/catalogs?restricted=true",
        Some(&key),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(!body.to_string().contains("\"docs\""), "{body}");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_owner_listing_pages_without_repeating_or_skipping_a_restricted_catalog() {
    // Arrange: reached, restricted and reached again, interleaved by name.
    let world = world().await;
    for (name, access) in [
        ("e-open", Some("write")),
        ("f-hidden", Some("none")),
        ("g-open", None),
        ("h-hidden", Some("none")),
        ("i-hidden", Some("none")),
    ] {
        world.create(name, access).await;
    }

    // Act: two at a time, until the last page.
    let mut seen: Vec<(String, bool)> = Vec::new();
    let mut after = String::new();
    for _ in 0..20 {
        let uri = format!("/api/v1/catalogs?restricted=true&limit=2&after={after}");
        let (status, body) = world.as_user("olive", "GET", &uri, None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        for row in body["catalogs"].as_array().unwrap() {
            seen.push((
                row["name"].as_str().unwrap().to_string(),
                row["restricted"].as_bool().unwrap_or(false),
            ));
        }
        match body["next"].as_str() {
            Some(next) => after = next.to_string(),
            None => break,
        }
    }

    // Assert: olive reaches `shared` and the open ones; the hidden ones are
    // marked; every name appears once, in order.
    let names: Vec<&str> = seen.iter().map(|(name, _)| name.as_str()).collect();
    let mut sorted = names.clone();
    sorted.sort_unstable();
    sorted.dedup();
    assert_eq!(names, sorted, "{seen:?}");
    for hidden in ["docs", "f-hidden", "h-hidden", "i-hidden"] {
        assert!(
            seen.contains(&(hidden.to_string(), true)),
            "{hidden}: {seen:?}"
        );
    }
    for open in ["e-open", "g-open", "shared"] {
        assert!(
            seen.contains(&(open.to_string(), false)),
            "{open}: {seen:?}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_owner_listing_pages_in_byte_order_whatever_the_databases_collation() {
    // Arrange: the column sorts as a locale that ignores punctuation does
    // (`aa` before `a-b`), unlike byte order (`a-b` before `aa`): an ICU
    // collation with shifted punctuation, which the test database can
    // build whatever its own default is.
    let world = world().await;
    world.create("aa", Some("none")).await;
    world.create("a-b", Some("none")).await;
    let pool = world.test.app.accounts().executor();
    sqlx::query(
        "CREATE COLLATION punctuation_ignored (provider = icu, locale = 'und-u-ka-shifted')",
    )
    .execute(pool)
    .await
    .expect("create the collation");
    sqlx::query("ALTER TABLE catalogs ALTER COLUMN name TYPE text COLLATE punctuation_ignored")
        .execute(pool)
        .await
        .expect("change the column's collation");

    // Act: one catalog per page.
    let mut seen: Vec<String> = Vec::new();
    let mut after = String::new();
    for _ in 0..20 {
        let uri = format!("/api/v1/catalogs?restricted=true&limit=1&after={after}");
        let (status, body) = world.as_user("olive", "GET", &uri, None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        seen.extend(
            body["catalogs"]
                .as_array()
                .unwrap()
                .iter()
                .map(|row| row["name"].as_str().unwrap().to_string()),
        );
        match body["next"].as_str() {
            Some(next) => after = next.to_string(),
            None => break,
        }
    }

    // Assert: every catalog once, in byte order.
    assert_eq!(seen, ["a-b", "aa", "docs", "shared"], "{seen:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_catalog_can_be_created_restricted_and_the_choice_is_validated_and_audited() {
    // Arrange
    let world = world().await;

    // Act
    let default_access: String =
        sqlx::query_scalar("SELECT member_access FROM catalogs WHERE name = 'shared'")
            .fetch_one(world.test.app.accounts().executor())
            .await
            .unwrap();
    let restricted_access: String =
        sqlx::query_scalar("SELECT member_access FROM catalogs WHERE name = 'docs'")
            .fetch_one(world.test.app.accounts().executor())
            .await
            .unwrap();
    let (bad_status, bad_body) = send(
        &world.test,
        "POST",
        "/api/v1/catalogs",
        Some(&world.root),
        Some(json!({ "name": "wrong", "owner": "staff", "member_access": "owner" })),
    )
    .await;
    let scoped =
        key_for_existing_user(&world.test, "olive", "scoped", Access::Admin, "shared").await;
    let (refused, _) = send(
        &world.test,
        "POST",
        "/api/v1/catalogs",
        Some(&scoped),
        Some(json!({ "name": "sneaky", "owner": "staff", "member_access": "none" })),
    )
    .await;
    let details: Vec<Value> = sqlx::query_scalar(
        "SELECT details FROM audit_entries WHERE action = 'catalog.created' ORDER BY id",
    )
    .fetch_all(world.test.app.accounts().executor())
    .await
    .unwrap();
    let created_wrong: i64 =
        sqlx::query_scalar("SELECT count(*) FROM catalogs WHERE name IN ('wrong', 'sneaky')")
            .fetch_one(world.test.app.accounts().executor())
            .await
            .unwrap();

    // Assert
    assert_eq!(default_access, "write", "the default stays write");
    assert_eq!(restricted_access, "none");
    assert_eq!(bad_status, StatusCode::BAD_REQUEST, "{bad_body}");
    assert_eq!(refused, StatusCode::FORBIDDEN);
    assert_eq!(created_wrong, 0, "a refused creation writes nothing");
    // The creation entry says `none`; the default entry does not mention it.
    assert!(
        details.iter().any(|entry| entry["member_access"] == "none"),
        "{details:?}"
    );
    assert!(
        details
            .iter()
            .filter(|entry| entry.get("member_access").is_none())
            .count()
            >= 1,
        "{details:?}"
    );
    // A restricted catalog is hidden from members from its first moment.
    let bob = world.listed("bob", "/api/v1/catalogs").await;
    assert_eq!(docs_in(&bob), None);
}

#[tokio::test(flavor = "multi_thread")]
async fn revoking_an_entitlement_takes_the_catalog_away_at_once_and_an_owner_can_grant_it() {
    // Arrange: mia holds a self-issued key on docs, with docs its default.
    let world = world().await;
    let mut mia = Browser::session_for(&world.test, "mia").await;
    let (status, created) = as_session(
        &mut mia,
        &world.test,
        "POST",
        "/api/v1/me/keys",
        Some(json!({
            "name": "mia-docs",
            "catalogs": [{ "catalog": "docs", "access": "read" }],
            "default_catalog": "docs",
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{created}");
    let secret = created["secret"].as_str().expect("a secret").to_string();
    let (before, whoami) = send(&world.test, "GET", "/api/v1/whoami", Some(&secret), None).await;
    assert_eq!(before, StatusCode::OK);
    assert_eq!(whoami["default_catalog"], "docs");
    let (status, tree) = send(
        &world.test,
        "GET",
        "/api/v1/catalogs/docs/tree",
        Some(&secret),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{tree}");

    // Act: olive revokes mia's entitlement.
    let (status, body) = world
        .as_user(
            "olive",
            "DELETE",
            "/api/v1/users/mia/entitlements/docs",
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // Assert: the session, the key and the MCP list all lose it, and the
    // key no longer names it as its default (it would name a catalog it
    // lost).
    assert_eq!(
        docs_in(&world.listed("mia", "/api/v1/catalogs").await),
        None
    );
    let (status, _) = world
        .as_user("mia", "GET", "/api/v1/catalogs/docs/tree", None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = send(
        &world.test,
        "GET",
        "/api/v1/catalogs/docs/tree",
        Some(&secret),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (_, whoami) = send(&world.test, "GET", "/api/v1/whoami", Some(&secret), None).await;
    assert!(whoami["default_catalog"].is_null(), "{whoami}");
    let principal = crate::mcp::testing::cached_principal(&world.test, &secret).await;
    let tools = crate::mcp::catalogs::list(&context(&world.test, principal, None), None)
        .await
        .unwrap();
    assert!(tools.catalogs.iter().all(|info| info.name != "docs"));

    // And the owner grants bob, who then reads it; revoking ends that.
    let (status, body) = world
        .as_user(
            "olive",
            "PUT",
            "/api/v1/users/bob/entitlements/docs",
            Some(json!({ "access": "write" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        docs_in(&world.listed("bob", "/api/v1/catalogs").await),
        Some(false)
    );
    let (status, _) = world
        .as_user("bob", "GET", "/api/v1/catalogs/docs/tree", None)
        .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = world
        .as_user(
            "olive",
            "DELETE",
            "/api/v1/users/bob/entitlements/docs",
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        docs_in(&world.listed("bob", "/api/v1/catalogs").await),
        None
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_admin_issued_key_keeps_its_stored_level_whatever_the_users_entitlements() {
    // Arrange: bob has no entitlement; an admin issued him a key on docs.
    let world = world().await;
    let secret = key_for_existing_user(&world.test, "bob", "bob-docs", Access::Read, "docs").await;

    // Act and assert: the key reads docs (the documented exception), his
    // console session does not.
    let (status, body) = send(
        &world.test,
        "GET",
        "/api/v1/catalogs/docs/tree",
        Some(&secret),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, _) = world
        .as_user("bob", "GET", "/api/v1/catalogs/docs/tree", None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_suspended_teams_catalog_is_refused_alike_to_a_member_who_does_not_reach_it() {
    // Arrange: `main` belongs to a suspended team, gives its members nothing;
    // mia is a plain member, otto is in no team.
    let test = app_with(&[("main", MAIN)], crate::config::Config::default()).await;
    let root = every_catalog_admin(&test).await;
    for user in ["mia", "otto", "olive"] {
        let (status, body) = send(
            &test,
            "POST",
            "/api/v1/users",
            Some(&root),
            Some(json!({ "name": user })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
    }
    suspend_catalogs(&test, &["main"]).await;
    let (status, body) = send(
        &test,
        "PUT",
        &format!("/api/v1/teams/{SUSPENDED_TEAM}/members/mia"),
        Some(&root),
        Some(json!({ "role": "member" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // Olive owns the team too (the fixture's own owner is an admin, who is
    // exempt from suspension).
    let (status, body) = send(
        &test,
        "PUT",
        &format!("/api/v1/teams/{SUSPENDED_TEAM}/members/olive"),
        Some(&root),
        Some(json!({ "role": "owner" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    sqlx::query("UPDATE catalogs SET member_access = 'none' WHERE name = 'main'")
        .execute(test.app.accounts().executor())
        .await
        .expect("restrict the catalog");
    let edit = Some(json!({ "description": "Changed." }));

    // Act
    let mut mia = Browser::session_for(&test, "mia").await;
    let mut otto = Browser::session_for(&test, "otto").await;
    let mut owner = Browser::session_for(&test, "olive").await;
    let from_member = as_session(
        &mut mia,
        &test,
        "PATCH",
        "/api/v1/catalogs/main",
        edit.clone(),
    )
    .await;
    let from_stranger = as_session(
        &mut otto,
        &test,
        "PATCH",
        "/api/v1/catalogs/main",
        edit.clone(),
    )
    .await;
    let unknown = as_session(
        &mut mia,
        &test,
        "PATCH",
        "/api/v1/catalogs/no-such-catalog",
        edit.clone(),
    )
    .await;
    let from_owner = as_session(&mut owner, &test, "PATCH", "/api/v1/catalogs/main", edit).await;

    // Assert: the three who may not edit get the one answer; the owner of
    // the suspended team is still told it is suspended.
    assert_eq!(from_member, from_stranger, "member vs stranger");
    // The refusal names the catalog asked for, so compare the rest.
    assert_eq!(from_member.0, unknown.0);
    assert_eq!(from_member.1["error"], unknown.1["error"]);
    assert_eq!(from_member.0, StatusCode::FORBIDDEN);
    assert_eq!(from_owner.0, StatusCode::FORBIDDEN, "{}", from_owner.1);
    assert_eq!(from_owner.1["error"], "Suspended", "{}", from_owner.1);
}
