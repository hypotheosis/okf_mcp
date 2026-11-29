//! Paging the credential listings (issue #1081): `GET /keys`, `GET /me/keys`,
//! `GET /me/grants` and the keys and codes of `GET /users/{name}` take
//! `after` and `limit` as the catalog listings do, and a scoped admin never
//! sees a key or code beyond its reach on any page.

use axum::http::StatusCode;
use chrono::{TimeDelta, Utc};
use serde_json::Value;

use crate::db::TEST_USER;
use crate::http::api::testing::{app, every_catalog_admin, keys, send, Browser, Payload};
use crate::mcp::testing::TestApp;
use crate::store::audit::AuditActor;
use crate::store::keys::{self as key_rows, Access, Grants, NewKey};
use crate::store::oauth::codes::{self, NewSignInCode};
use crate::store::oauth::testing::{insert_client, insert_grant};

/// Creates a read key named `name` (the actor too) of [`TEST_USER`] that
/// reaches `catalogs`.
async fn make_key(test: &TestApp, name: &str, catalogs: &[&str]) -> String {
    let grants: Vec<String> = catalogs.iter().map(|name| (*name).to_string()).collect();
    key_rows::create_with_id(
        test.app.accounts().executor(),
        &NewKey {
            name,
            access: Access::Read,
            maintenance_report: false,
            grants: Grants::Catalogs(&grants),
            default_catalog: None,
            actor: name,
            user: TEST_USER,
            self_issued: false,
            expires_at: None,
            levels: &[],
        },
        &AuditActor::cli(),
        Utc::now(),
    )
    .await
    .expect("create a key")
    .id
}

/// Mints a sign-in code named `name` of [`TEST_USER`] that reaches `catalogs`.
async fn make_code(test: &TestApp, name: &str, catalogs: &[&str]) -> String {
    let grants: Vec<String> = catalogs.iter().map(|name| (*name).to_string()).collect();
    codes::create(
        test.app.accounts().executor(),
        &NewSignInCode {
            name,
            access: Access::Read,
            grants: Grants::Catalogs(&grants),
            default_catalog: None,
            actor: "example-actor",
            expires_at: Utc::now() + TimeDelta::hours(1),
            user: TEST_USER,
        },
        &AuditActor::cli(),
        Utc::now(),
    )
    .await
    .expect("mint a code")
    .id
}

/// The names in `body[field]`.
fn names(body: &Value, field: &str) -> Vec<String> {
    body[field]
        .as_array()
        .unwrap_or_else(|| panic!("no `{field}` in {body}"))
        .iter()
        .map(|item| item["name"].as_str().expect("a name").to_string())
        .collect()
}

/// Walks `uri` (which ends in `?` or `&`) a page of `limit` at a time with
/// `key`, returning the names on each page and checking that `next` is
/// absent exactly on the last.
async fn walk(test: &TestApp, key: &str, uri: &str, field: &str, limit: u32) -> Vec<Vec<String>> {
    let mut pages = Vec::new();
    let mut after: Option<String> = None;
    let mut rounds = 0;
    loop {
        rounds += 1;
        assert!(rounds < 200, "a walk that does not end");
        let cursor = after
            .as_deref()
            .map_or(String::new(), |c| format!("&after={c}"));
        let (status, body) = send(
            test,
            "GET",
            &format!("{uri}limit={limit}{cursor}"),
            Some(key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        pages.push(names(&body, field));
        match body["next"].as_str() {
            Some(next) => after = Some(next.to_string()),
            None => return pages,
        }
        assert!(pages.len() < 100, "a walk that does not end");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn pages_of_keys_walk_the_whole_listing_in_order_through_additions_and_removals() {
    // Arrange: nine keys, the whole listing in one page first.
    let test = app().await;
    let root = every_catalog_admin(&test).await;
    for index in 0..9 {
        make_key(&test, &format!("k{index}"), &["main"]).await;
    }
    let (_, all) = send(&test, "GET", "/api/v1/keys", Some(&root), None).await;
    let whole = names(&all, "keys");
    assert!(all.get("next").is_none(), "{all}");

    // Act and assert: every page size reassembles the listing, and `next` is
    // absent on a last page that is exactly full.
    for limit in [1, 2, 4, whole.len() as u32, whole.len() as u32 + 1] {
        let pages = walk(&test, &root, "/api/v1/keys?", "keys", limit).await;
        assert_eq!(pages.concat(), whole, "limit {limit}");
        assert!(pages.iter().all(|page| page.len() <= limit as usize));
        assert!(
            pages.last().is_some_and(|page| !page.is_empty()),
            "{pages:?}"
        );
    }

    // Between pages a key is added before the cursor and one after, and the
    // last row of the first page is deleted: nothing before the cursor
    // repeats and nothing after it is missed, though the row the cursor names
    // is gone.
    let (_, first) = send(&test, "GET", "/api/v1/keys?limit=4", Some(&root), None).await;
    let shown = names(&first, "keys");
    let last_id = first["keys"][3]["id"].as_str().expect("an id").to_string();
    let next = first["next"].as_str().expect("a next").to_string();
    make_key(&test, "a-early", &["main"]).await;
    make_key(&test, "zz-late", &["main"]).await;
    sqlx::query("DELETE FROM api_keys WHERE id = $1")
        .bind(&last_id)
        .execute(test.app.accounts().executor())
        .await
        .expect("delete the last row of the first page");
    let (_, second) = send(
        &test,
        "GET",
        &format!("/api/v1/keys?limit=100&after={next}"),
        Some(&root),
        None,
    )
    .await;
    let rest = names(&second, "keys");
    let mut expected: Vec<String> = whole[4..].to_vec();
    expected.push("zz-late".to_string());
    expected.sort();
    assert_eq!(rest, expected, "after {shown:?}");
    assert!(rest.iter().all(|name| !shown.contains(name)));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_page_continues_after_a_row_renamed_since_and_shows_it_once_by_its_new_place() {
    // Arrange: nine keys and a first page of four.
    let test = app().await;
    let root = every_catalog_admin(&test).await;
    for index in 0..9 {
        make_key(&test, &format!("k{index}"), &["main"]).await;
    }
    let (_, all) = send(&test, "GET", "/api/v1/keys", Some(&root), None).await;
    let whole = names(&all, "keys");
    let (_, first) = send(&test, "GET", "/api/v1/keys?limit=4", Some(&root), None).await;
    let last_id = first["keys"][3]["id"].as_str().expect("an id").to_string();
    let next = first["next"].as_str().expect("a next").to_string();

    // Act: the last row shown is renamed to sort after everything, then the
    // rest is read from the cursor.
    key_rows::rename_by_id(test.app.accounts().executor(), &last_id, "zz-renamed")
        .await
        .expect("rename a key");
    let (_, second) = send(
        &test,
        "GET",
        &format!("/api/v1/keys?limit=100&after={next}"),
        Some(&root),
        None,
    )
    .await;

    // Assert: the cursor held a position, so nothing after it is missed and
    // the renamed key is shown once more, where its new name sorts.
    let mut expected: Vec<String> = whole[4..].to_vec();
    expected.push("zz-renamed".to_string());
    expected.sort();
    assert_eq!(names(&second, "keys"), expected);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cursor_ending_at_a_name_and_actor_far_past_the_prefix_is_followed() {
    // Arrange: a key with a very long name (also its actor), then a later one.
    let test = app().await;
    let root = every_catalog_admin(&test).await;
    let longest = "a".repeat(2_000);
    make_key(&test, &longest, &["main"]).await;
    make_key(&test, "z", &["main"]).await;

    // Act: a page of one, and the page the `next` it gave leads to.
    let pages = walk(&test, &root, "/api/v1/keys?", "keys", 1).await;

    // Assert: the cursor of the long key was followed, not refused.
    assert_eq!(
        pages,
        vec![
            vec![longest],
            vec!["root".to_string()],
            vec!["z".to_string()]
        ]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_scoped_admin_never_sees_an_out_of_reach_key_on_any_page() {
    // Arrange: the main-only admin, keys inside its reach, and keys beyond it
    // (on `other`, on both, on every catalog) between them.
    let test = app().await;
    let fixture = keys(&test).await;
    for index in 0..6 {
        make_key(&test, &format!("inside-{index}"), &["main"]).await;
        make_key(&test, &format!("outside-{index}"), &["other"]).await;
        make_key(&test, &format!("both-{index}"), &["main", "other"]).await;
    }

    // Act: a page at a time, of one, so every page holds at most one key.
    let pages = walk(&test, &fixture.admin, "/api/v1/keys?", "keys", 1).await;

    // Assert: only inside keys on any page; each appears once; the walk holds
    // everything the unpaged listing does.
    let seen = pages.concat();
    assert!(
        seen.iter()
            .all(|name| !name.starts_with("outside-") && !name.starts_with("both-")),
        "{seen:?}"
    );
    for index in 0..6 {
        assert_eq!(
            seen.iter()
                .filter(|name| **name == format!("inside-{index}"))
                .count(),
            1
        );
    }
    let (_, whole) = send(&test, "GET", "/api/v1/keys", Some(&fixture.admin), None).await;
    assert_eq!(seen, names(&whole, "keys"));
    // Even a page large enough to hold every key of the table is clean.
    let (_, big) = send(
        &test,
        "GET",
        "/api/v1/keys?limit=1000",
        Some(&fixture.admin),
        None,
    )
    .await;
    assert!(names(&big, "keys")
        .iter()
        .all(|name| !name.starts_with("outside-")));
}

#[tokio::test(flavor = "multi_thread")]
async fn the_limit_defaults_to_one_hundred_caps_at_one_thousand_and_a_bad_one_is_refused() {
    // Arrange: 1,100 keys in the table, in bulk.
    let test = app().await;
    let root = every_catalog_admin(&test).await;
    sqlx::query(
        "INSERT INTO api_keys (name, sha256, access, all_catalogs, actor, user_id, created_at, \
                              revoked_at) \
         SELECT 'bulk-' || lpad(n::text, 5, '0'), \
                decode(md5(n::text) || md5('x' || n::text), 'hex'), 'read', true, 'a', \
                (SELECT id FROM users WHERE name = $1), now(), now() \
         FROM generate_series(1, 1100) AS n",
    )
    .bind(TEST_USER)
    .execute(test.app.accounts().executor())
    .await
    .expect("insert keys");

    // Act
    let count = |uri: &'static str| {
        let (test, root) = (&test, &root);
        async move {
            let (status, body) = send(test, "GET", uri, Some(root), None).await;
            (
                status,
                body["keys"].as_array().map(Vec::len),
                body["next"].is_string(),
            )
        }
    };
    let default = count("/api/v1/keys").await;
    let zero = count("/api/v1/keys?limit=0").await;
    let ten = count("/api/v1/keys?limit=10").await;
    let huge = count("/api/v1/keys?limit=5000").await;
    let max = count("/api/v1/keys?limit=1000").await;
    let words = count("/api/v1/keys?limit=many").await;
    let negative = count("/api/v1/keys?limit=-1").await;

    // Assert
    assert_eq!(default, (StatusCode::OK, Some(100), true));
    assert_eq!(zero, (StatusCode::OK, Some(100), true));
    assert_eq!(ten, (StatusCode::OK, Some(10), true));
    assert_eq!(huge, (StatusCode::OK, Some(1000), true));
    assert_eq!(max, (StatusCode::OK, Some(1000), true));
    assert_eq!(words.0, StatusCode::BAD_REQUEST);
    assert_eq!(negative.0, StatusCode::BAD_REQUEST);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cursor_this_server_did_not_give_is_a_400_naming_after_on_every_listing() {
    let test = app().await;
    let root = every_catalog_admin(&test).await;
    make_key(&test, "one", &["main"]).await;
    let (_, page) = send(&test, "GET", "/api/v1/keys?limit=1", Some(&root), None).await;
    let good = page["next"].as_str().expect("a next").to_string();
    let mut browser = Browser::session_for(&test, TEST_USER).await;

    for bad in ["not-a-cursor", "AAAA", "%20", "bnVsbA", &format!("{good}=")] {
        for uri in [
            format!("/api/v1/keys?after={bad}"),
            format!("/api/v1/users/{TEST_USER}?keys_after={bad}"),
            format!("/api/v1/users/{TEST_USER}?codes_after={bad}"),
        ] {
            let (status, body) = send(&test, "GET", &uri, Some(&root), None).await;
            if bad == "%20" {
                // Blank is "no cursor", as in the catalog listings.
                assert_eq!(status, StatusCode::OK, "{uri}: {body}");
                continue;
            }
            assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}: {body}");
            assert!(body.to_string().contains("after"), "{uri}: {body}");
        }
        for uri in [
            format!("/api/v1/me/keys?after={bad}"),
            format!("/api/v1/me/grants?after={bad}"),
        ] {
            let (status, body) = browser
                .send(&test, "GET", &uri, Payload::Empty)
                .await
                .parts();
            if bad == "%20" {
                assert_eq!(status, StatusCode::OK, "{uri}: {body}");
                continue;
            }
            assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}: {body}");
            assert!(body.to_string().contains("after"), "{uri}: {body}");
        }
    }
    // The cursor of one listing is not a cursor of another kind of row.
    let (_, codes_page) = send(
        &test,
        "GET",
        &format!("/api/v1/users/{TEST_USER}?list=codes&limit=1"),
        Some(&root),
        None,
    )
    .await;
    assert!(codes_page.get("codes_next").is_none(), "{codes_page}");
    let (status, _) = send(
        &test,
        "GET",
        &format!("/api/v1/users/{TEST_USER}?list=codes&codes_after={good}"),
        Some(&root),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test(flavor = "multi_thread")]
async fn my_keys_and_my_grants_page_with_a_cursor_and_cover_each_row_once() {
    // Arrange: seven keys and five grants of the signed-in user.
    let test = app().await;
    for index in 0..7 {
        make_key(&test, &format!("mine-{index}"), &["main"]).await;
    }
    let client = insert_client(
        test.app.accounts().executor(),
        "https://client.example.com/client.json",
        "Example",
        Utc::now(),
    )
    .await;
    // The user's grants: rows of kind `oauth` owned by the user.
    for _ in 0..5 {
        let id = insert_grant(
            test.app.accounts().executor(),
            &client,
            Access::Read,
            &["main"],
            Utc::now(),
        )
        .await;
        sqlx::query(
            "UPDATE api_keys SET user_id = (SELECT id FROM users WHERE name = $1) WHERE id = $2",
        )
        .bind(TEST_USER)
        .bind(&id)
        .execute(test.app.accounts().executor())
        .await
        .expect("own the grant");
    }
    let mut browser = Browser::session_for(&test, TEST_USER).await;

    for (uri, field, total) in [
        ("/api/v1/me/keys", "keys", 7),
        ("/api/v1/me/grants", "grants", 5),
    ] {
        let (_, whole) = browser
            .send(&test, "GET", uri, Payload::Empty)
            .await
            .parts();
        assert!(whole.get("next").is_none(), "{whole}");
        let all: Vec<String> = whole[field]
            .as_array()
            .expect("rows")
            .iter()
            .map(|row| row["id"].as_str().expect("an id").to_string())
            .collect();
        assert_eq!(all.len(), total);

        // Act: a page of two at a time.
        let mut seen = Vec::new();
        let mut after = String::new();
        let mut pages = 0;
        let mut rounds = 0;
        loop {
            rounds += 1;
            assert!(rounds < 200, "a walk that does not end");
            let (status, page) = browser
                .send(
                    &test,
                    "GET",
                    &format!("{uri}?limit=2{after}"),
                    Payload::Empty,
                )
                .await
                .parts();
            assert_eq!(status, StatusCode::OK, "{page}");
            seen.extend(
                page[field]
                    .as_array()
                    .expect("rows")
                    .iter()
                    .map(|row| row["id"].as_str().expect("an id").to_string()),
            );
            pages += 1;
            match page["next"].as_str() {
                Some(next) => after = format!("&after={next}"),
                None => break,
            }
        }

        // Assert
        assert_eq!(seen, all, "{uri}");
        assert_eq!(pages, total.div_ceil(2), "{uri}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_users_keys_and_codes_page_on_their_own_cursors() {
    // Arrange: five keys (plus the fixture's none) and four codes.
    let test = app().await;
    let root = every_catalog_admin(&test).await;
    for index in 0..5 {
        make_key(&test, &format!("key-{index}"), &["main"]).await;
    }
    for index in 0..4 {
        make_code(&test, &format!("code-{index}"), &["main"]).await;
    }
    let base = format!("/api/v1/users/{TEST_USER}");
    let (_, whole) = send(&test, "GET", &base, Some(&root), None).await;
    let all_keys = names(&whole, "keys");
    let all_codes = names(&whole, "codes");
    assert!(whole.get("keys_next").is_none() && whole.get("codes_next").is_none());

    // Act: the keys alone, then the codes alone.
    let mut keys_seen = Vec::new();
    let mut after = String::new();
    let mut rounds = 0;
    loop {
        rounds += 1;
        assert!(rounds < 200, "a walk that does not end");
        let (status, page) = send(
            &test,
            "GET",
            &format!("{base}?list=keys&limit=2{after}"),
            Some(&root),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{page}");
        assert!(page["codes"].as_array().expect("codes").is_empty());
        assert!(page.get("codes_next").is_none());
        keys_seen.extend(names(&page, "keys"));
        match page["keys_next"].as_str() {
            Some(next) => after = format!("&keys_after={next}"),
            None => break,
        }
    }
    let mut codes_seen = Vec::new();
    let mut after = String::new();
    let mut rounds = 0;
    loop {
        rounds += 1;
        assert!(rounds < 200, "a walk that does not end");
        let (status, page) = send(
            &test,
            "GET",
            &format!("{base}?list=codes&limit=3{after}"),
            Some(&root),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{page}");
        assert!(page["keys"].as_array().expect("keys").is_empty());
        assert!(page.get("keys_next").is_none());
        codes_seen.extend(names(&page, "codes"));
        match page["codes_next"].as_str() {
            Some(next) => after = format!("&codes_after={next}"),
            None => break,
        }
    }

    // Both lists in one request: each has its own cursor.
    let (_, both) = send(&test, "GET", &format!("{base}?limit=2"), Some(&root), None).await;

    // Assert
    assert_eq!(keys_seen, all_keys);
    assert_eq!(codes_seen, all_codes);
    assert_eq!(names(&both, "keys"), all_keys[..2]);
    assert_eq!(names(&both, "codes"), all_codes[..2]);
    assert!(both["keys_next"].is_string() && both["codes_next"].is_string());
    let (status, body) = send(
        &test,
        "GET",
        &format!("{base}?list=nope"),
        Some(&root),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body.to_string().contains("list"), "{body}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_scoped_admin_never_sees_an_out_of_reach_key_or_code_of_a_user_on_any_page() {
    // Arrange
    let test = app().await;
    let fixture = keys(&test).await;
    for index in 0..5 {
        make_key(&test, &format!("in-{index}"), &["main"]).await;
        make_key(&test, &format!("out-{index}"), &["main", "other"]).await;
        make_code(&test, &format!("code-in-{index}"), &["main"]).await;
        make_code(&test, &format!("code-out-{index}"), &["main", "other"]).await;
    }
    let base = format!("/api/v1/users/{TEST_USER}");

    // Act: one row a page, both lists.
    let mut seen_keys = Vec::new();
    let mut seen_codes = Vec::new();
    for (list, field, cursor, sink) in [
        ("keys", "keys", "keys_after", &mut seen_keys),
        ("codes", "codes", "codes_after", &mut seen_codes),
    ] {
        let mut after = String::new();
        let mut rounds = 0;
        loop {
            rounds += 1;
            assert!(rounds < 200, "a walk that does not end");
            let (status, page) = send(
                &test,
                "GET",
                &format!("{base}?list={list}&limit=1{after}"),
                Some(&fixture.admin),
                None,
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{page}");
            assert!(page[field].as_array().expect("rows").len() <= 1);
            sink.extend(names(&page, field));
            match page[format!("{field}_next")].as_str() {
                Some(next) => after = format!("&{cursor}={next}"),
                None => break,
            }
        }
    }

    // Assert
    assert!(
        seen_keys.iter().all(|name| !name.starts_with("out-")),
        "{seen_keys:?}"
    );
    assert!(
        seen_codes.iter().all(|name| !name.starts_with("code-out-")),
        "{seen_codes:?}"
    );
    assert_eq!(
        seen_codes
            .iter()
            .filter(|name| name.starts_with("code-in-"))
            .count(),
        5
    );
    assert_eq!(
        seen_keys
            .iter()
            .filter(|name| name.starts_with("in-"))
            .count(),
        5
    );
}
