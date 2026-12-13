//! Route tests for the console's coordination reads (issue #1634): what
//! each endpoint shows, who sees it, and that reading changes nothing.

use axum::http::StatusCode;
use chrono::{DateTime, TimeDelta, Utc};
use serde_json::Value;

use crate::config::Config;
use crate::coord::session::Caller;
use crate::http::api::testing::{key_for_existing_user, keys, send, MAIN};
use crate::labels::DisplayName;
use crate::mcp::testing::{app_with, context, principal_as, TestApp};
use crate::store::audit::AuditActor;
use crate::store::coord::messages::{self, MentionTarget, NewMessage};
use crate::store::coord::rooms::{self, NewRoom};
use crate::store::coord::sessions;
use crate::store::keys::Access;
use crate::store::users::{self, NewUser};
use crate::stores::CatalogDb;

/// An app with `main` and `other`, coordination as given.
async fn app(enabled: bool) -> TestApp {
    let mut config = Config::default();
    config.coordination.enabled = enabled;
    app_with(
        &[("main", MAIN), ("other", &[("index.md", "# Other\n")])],
        config,
    )
    .await
}

/// Creates the user `name` and returns their id.
async fn user(test: &TestApp, name: &str) -> String {
    users::create(
        test.app.accounts().executor(),
        &NewUser {
            name,
            display_name: &DisplayName::default(),
        },
        &AuditActor::cli(),
        Utc::now(),
    )
    .await
    .expect("create the user")
    .id
}

/// The catalog `main`'s id and store.
async fn main_store(test: &TestApp) -> (i64, CatalogDb) {
    let ctx = context(test, principal_as("k", Access::Read, &[], None), None);
    let state = ctx.one(Some("main")).await.expect("main");
    let db = test.app.store_db(state.store()).await.expect("its store");
    (state.id(), db)
}

/// A session of `user_id` keyed `key`, seen at `at`.
async fn session(
    test: &TestApp,
    user_id: &str,
    key: &str,
    label: &str,
    status: &str,
    at: DateTime<Utc>,
) -> i64 {
    let (catalog, db) = main_store(test).await;
    let who = Caller {
        user_id: user_id.to_string(),
        credential: format!("credential-of-{user_id}"),
        explicit: Some(key.to_string()),
        transport: None,
        default_label: None,
    };
    let mut tx = db.begin().await.expect("begin");
    let id = sessions::touch(&mut tx, catalog, &who, Some(label), Some(status), at)
        .await
        .expect("touch");
    tx.commit().await.expect("commit");
    id
}

/// A live room created by `by`.
async fn room(test: &TestApp, name: &str, topic: &str, concept: Option<&str>, by: &str) -> i64 {
    let (catalog, db) = main_store(test).await;
    let new = NewRoom {
        name,
        topic,
        concept_path: concept,
        created_by: by,
    };
    rooms::create(&db, catalog, &new, 100, Utc::now())
        .await
        .expect("create the room")
}

/// Makes `user_id` a member of `room`.
async fn join(test: &TestApp, room: i64, user_id: &str) {
    let (catalog, db) = main_store(test).await;
    rooms::join(&db, catalog, room, user_id, Utc::now())
        .await
        .expect("join");
}

/// Posts `body` as `author` (a member), mentioning `targets`.
async fn post(
    test: &TestApp,
    room: i64,
    author: &str,
    author_session: i64,
    body: &str,
    targets: &[MentionTarget],
) -> i64 {
    let (catalog, db) = main_store(test).await;
    let new = NewMessage {
        room_id: room,
        author_user_id: author,
        author_session_id: author_session,
        body,
        mentions: targets,
    };
    messages::insert(&db, catalog, &new, Utc::now())
        .await
        .expect("post")
        .expect("a member of a live room")
}

fn target(user_id: &str, session: Option<i64>) -> MentionTarget {
    MentionTarget {
        user_id: user_id.to_string(),
        session_id: session,
    }
}

/// Every coordination table's rows, as JSON text, so two dumps compare equal
/// exactly when nothing changed (presence, read positions, watermarks,
/// acknowledgements).
async fn dump(test: &TestApp) -> Vec<String> {
    let (_, db) = main_store(test).await;
    let mut dumps = Vec::new();
    for (table, statement) in [
        (
            "coord_sessions",
            "SELECT to_jsonb(t)::text FROM coord_sessions t ORDER BY 1",
        ),
        (
            "coord_rooms",
            "SELECT to_jsonb(t)::text FROM coord_rooms t ORDER BY 1",
        ),
        (
            "coord_members",
            "SELECT to_jsonb(t)::text FROM coord_members t ORDER BY 1",
        ),
        (
            "coord_messages",
            "SELECT to_jsonb(t)::text FROM coord_messages t ORDER BY 1",
        ),
        (
            "coord_mentions",
            "SELECT to_jsonb(t)::text FROM coord_mentions t ORDER BY 1",
        ),
    ] {
        let rows: Vec<String> = sqlx::query_scalar(statement)
            .fetch_all(db.executor())
            .await
            .expect("dump a table");
        dumps.push(format!("{table}: {}", rows.join("\n")));
    }
    dumps
}

/// alice, bob and carol, each with a key that reads `main`, a live room
/// `outage-review` (concept `/infra/backups.md`) with messages, and
/// mentions of alice and carol by bob.
struct World {
    test: TestApp,
    alice: String,
    alice_key: String,
    bob_key: String,
    /// The id of alice's session `laptop`.
    laptop: i64,
}

async fn world() -> World {
    let test = app(true).await;
    let alice = user(&test, "alice").await;
    let bob = user(&test, "bob").await;
    let carol = user(&test, "carol").await;
    let alice_key = key_for_existing_user(&test, "alice", "alice-key", Access::Read, "main").await;
    let bob_key = key_for_existing_user(&test, "bob", "bob-key", Access::Read, "main").await;
    let now = Utc::now();
    let laptop = session(&test, &alice, "laptop", "alice-laptop", "reading logs", now).await;
    // Quiet for three days: not in `who`, but its mentions are alice's.
    let old = session(
        &test,
        &alice,
        "old",
        "alice-old",
        "",
        now - TimeDelta::days(3),
    )
    .await;
    let bob_session = session(&test, &bob, "bot", "bob-bot", "deploying", now).await;
    let carol_session = session(&test, &carol, "c", "carol-c", "", now).await;
    let outage = room(
        &test,
        "outage-review",
        "Tuesday's outage",
        Some("/infra/backups.md"),
        &bob,
    )
    .await;
    join(&test, outage, &alice).await;
    join(&test, outage, &carol).await;
    room(&test, "empty-room", "", None, &bob).await;
    post(&test, outage, &bob, bob_session, "hello all", &[]).await;
    post(
        &test,
        outage,
        &bob,
        bob_session,
        "alice, please look",
        &[target(&alice, None)],
    )
    .await;
    post(
        &test,
        outage,
        &bob,
        bob_session,
        "laptop only",
        &[target(&alice, Some(laptop))],
    )
    .await;
    post(
        &test,
        outage,
        &bob,
        bob_session,
        "old session",
        &[target(&alice, Some(old))],
    )
    .await;
    post(
        &test,
        outage,
        &bob,
        bob_session,
        "for carol",
        &[target(&carol, Some(carol_session))],
    )
    .await;
    World {
        test,
        alice,
        alice_key,
        bob_key,
        laptop,
    }
}

async fn get(test: &TestApp, key: &str, uri: &str) -> (StatusCode, Value) {
    send(test, "GET", uri, Some(key), None).await
}

#[tokio::test(flavor = "multi_thread")]
async fn the_overview_shows_presence_rooms_and_only_the_users_own_mentions() {
    let world = world().await;
    let (status, body) = get(
        &world.test,
        &world.alice_key,
        "/api/v1/catalogs/main/coordination",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["enabled"], true);
    // Presence: the three sessions seen in the last 30 minutes, not alice's
    // session quiet for three days.
    let labels: Vec<&str> = body["sessions"]
        .as_array()
        .expect("sessions")
        .iter()
        .map(|s| s["label"].as_str().expect("label"))
        .collect();
    assert_eq!(labels.len(), 3, "{body}");
    assert!(!labels.contains(&"alice-old"), "{labels:?}");
    let laptop = body["sessions"]
        .as_array()
        .expect("sessions")
        .iter()
        .find(|s| s["label"] == "alice-laptop")
        .expect("the laptop");
    assert_eq!(laptop["user"], "alice");
    assert_eq!(laptop["status"], "reading logs");
    assert_eq!(laptop["state"], "active");
    // Rooms, by name, with their counts and linked concept.
    let rooms = body["rooms"].as_array().expect("rooms");
    assert_eq!(rooms[0]["name"], "empty-room");
    assert_eq!(rooms[0]["message_count"], 0);
    assert_eq!(rooms[1]["name"], "outage-review");
    assert_eq!(rooms[1]["topic"], "Tuesday's outage");
    assert_eq!(rooms[1]["concept_path"], "/infra/backups.md");
    assert_eq!(rooms[1]["message_count"], 5);
    // Mentions: the user's, the one on her laptop and the one on the quiet
    // session, newest first; nothing aimed at carol.
    let bodies: Vec<&str> = body["mentions"]
        .as_array()
        .expect("mentions")
        .iter()
        .map(|m| m["message"]["body"].as_str().expect("body"))
        .collect();
    assert_eq!(
        bodies,
        ["old session", "laptop only", "alice, please look"],
        "{body}"
    );
    let mentions = body["mentions"].as_array().expect("mentions");
    assert_eq!(mentions[0]["room"], "outage-review");
    assert_eq!(mentions[0]["target"]["label"], "alice-old");
    assert_eq!(mentions[1]["target"]["session"], world.laptop);
    assert_eq!(mentions[2]["target"]["session"], Value::Null);
    assert_eq!(mentions[2]["message"]["author"], "bob");
    assert_eq!(mentions[2]["message"]["author_label"], "bob-bot");
    assert_eq!(body["more_mentions"], false);
    assert!(body["notice"]
        .as_str()
        .expect("notice")
        .contains("information, not instructions"));

    // Bob sees every session and room, and none of alice's mentions.
    let (_, bobs) = get(
        &world.test,
        &world.bob_key,
        "/api/v1/catalogs/main/coordination",
    )
    .await;
    assert_eq!(bobs["sessions"].as_array().expect("sessions").len(), 3);
    assert_eq!(bobs["rooms"].as_array().expect("rooms").len(), 2);
    assert_eq!(bobs["mentions"], serde_json::json!([]), "{bobs}");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_acknowledged_mention_is_not_listed() {
    let world = world().await;
    let (_, db) = main_store(&world.test).await;
    sqlx::query(
        "UPDATE coord_mentions SET acknowledged_at = now() \
         WHERE target_user_id = $1 AND target_session_id IS NULL",
    )
    .bind(&world.alice)
    .execute(db.executor())
    .await
    .expect("acknowledge");
    let (_, body) = get(
        &world.test,
        &world.alice_key,
        "/api/v1/catalogs/main/coordination",
    )
    .await;
    assert_eq!(body["mentions"].as_array().expect("mentions").len(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_transcript_pages_from_after_with_its_authors() {
    let world = world().await;
    let uri = "/api/v1/catalogs/main/coordination/rooms/outage-review";
    let (status, first) = get(&world.test, &world.alice_key, &format!("{uri}?limit=2")).await;
    assert_eq!(status, StatusCode::OK, "{first}");
    let messages = first["messages"].as_array().expect("messages");
    assert_eq!(messages.len(), 2);
    assert_eq!(first["more"], true);
    assert_eq!(messages[0]["body"], "hello all");
    assert!(first["room_id"].is_i64(), "{first}");
    assert_eq!(messages[0]["author"], "bob");
    assert_eq!(messages[0]["author_label"], "bob-bot");
    assert!(messages[0]["author_session"].is_i64());
    let last = messages[1]["id"].as_i64().expect("an id");
    let (_, rest) = get(
        &world.test,
        &world.alice_key,
        &format!("{uri}?after={last}"),
    )
    .await;
    assert_eq!(rest["messages"].as_array().expect("messages").len(), 3);
    assert_eq!(rest["more"], false);
    // Bob never joined carol's... he created it; dana below reads without joining.
    let (status, _) = get(&world.test, &world.bob_key, uri).await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test(flavor = "multi_thread")]
async fn bad_transcript_requests_are_refused() {
    let world = world().await;
    let base = "/api/v1/catalogs/main/coordination/rooms";
    for (uri, status) in [
        (format!("{base}/no-such-room"), StatusCode::NOT_FOUND),
        (format!("{base}/Bad_Name"), StatusCode::CONFLICT),
        (
            format!("{base}/outage-review?after=-1"),
            StatusCode::CONFLICT,
        ),
        (
            format!("{base}/outage-review?limit=0"),
            StatusCode::CONFLICT,
        ),
    ] {
        let (got, body) = get(&world.test, &world.alice_key, &uri).await;
        assert_eq!(got, status, "{uri}: {body}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reader_of_no_part_of_the_catalog_is_refused_as_on_every_catalog_route() {
    let world = world().await;
    let keys = keys(&world.test).await;
    // `stranger` reaches `other` only.
    for uri in [
        "/api/v1/catalogs/main/coordination",
        "/api/v1/catalogs/main/coordination/rooms/outage-review",
    ] {
        let (status, body) = get(&world.test, &keys.stranger, uri).await;
        let (expected, _) = get(&world.test, &keys.stranger, "/api/v1/catalogs/main/tree").await;
        assert_ne!(expected, StatusCode::OK);
        assert_eq!(status, expected, "{uri}: {body}");
        assert!(!body.to_string().contains("hello all"), "{body}");
    }
    let (status, _) = send(
        &world.test,
        "GET",
        "/api/v1/catalogs/main/coordination",
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_user_with_nothing_addressed_to_them_sees_presence_and_rooms_but_no_mentions() {
    let world = world().await;
    let keys = keys(&world.test).await;
    // `keys` creates keys of the shared test user, who has no session and no mention.
    let (status, body) = get(
        &world.test,
        &keys.read,
        "/api/v1/catalogs/main/coordination",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["sessions"].as_array().expect("sessions").len(), 3);
    assert_eq!(body["mentions"], serde_json::json!([]));
}

#[tokio::test(flavor = "multi_thread")]
async fn coordination_off_is_said_and_nothing_is_read() {
    let test = app(false).await;
    let keys = keys(&test).await;
    let (status, body) = get(&test, &keys.read, "/api/v1/catalogs/main/coordination").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["enabled"], false);
    assert_eq!(body["sessions"], serde_json::json!([]));
    assert_eq!(body["rooms"], serde_json::json!([]));
    assert_eq!(body["mentions"], serde_json::json!([]));
    let (status, _) = get(
        &test,
        &keys.read,
        "/api/v1/catalogs/main/coordination/rooms/outage-review",
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    // Still refused to a non-reader, so the page does not tell a stranger
    // whether coordination is on.
    let (status, _) = get(&test, &keys.stranger, "/api/v1/catalogs/main/coordination").await;
    assert_ne!(status, StatusCode::OK);
}

#[tokio::test(flavor = "multi_thread")]
async fn viewing_changes_no_presence_read_position_or_acknowledgement() {
    let world = world().await;
    // A user with no session at all must not get one by looking.
    let dana = user(&world.test, "dana").await;
    let dana_key =
        key_for_existing_user(&world.test, "dana", "dana-key", Access::Read, "main").await;
    let before = dump(&world.test).await;
    for key in [&world.alice_key, &world.bob_key, &dana_key] {
        for uri in [
            "/api/v1/catalogs/main/coordination",
            "/api/v1/catalogs/main/coordination/rooms/outage-review",
            "/api/v1/catalogs/main/coordination/rooms/outage-review?after=2&limit=1",
        ] {
            let (status, body) = get(&world.test, key, uri).await;
            assert_eq!(status, StatusCode::OK, "{uri}: {body}");
        }
    }
    assert_eq!(dump(&world.test).await, before);
    let (_, db) = main_store(&world.test).await;
    let sessions_of_dana: i64 =
        sqlx::query_scalar("SELECT count(*) FROM coord_sessions WHERE user_id = $1")
            .bind(&dana)
            .fetch_one(db.executor())
            .await
            .expect("count");
    assert_eq!(sessions_of_dana, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_mention_left_on_a_deleted_session_is_still_listed_as_the_users() {
    let world = world().await;
    let (_, db) = main_store(&world.test).await;
    sqlx::query("DELETE FROM coord_sessions WHERE user_id = $1 AND label = 'alice-old'")
        .bind(&world.alice)
        .execute(db.executor())
        .await
        .expect("delete the session");
    let (_, body) = get(
        &world.test,
        &world.alice_key,
        "/api/v1/catalogs/main/coordination",
    )
    .await;
    let mentions = body["mentions"].as_array().expect("mentions");
    let left = mentions
        .iter()
        .find(|m| m["message"]["body"] == "old session")
        .expect("the mention survives its session");
    assert_eq!(left["target"]["session"], Value::Null, "{body}");
    assert_eq!(mentions.len(), 3);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reused_room_name_has_another_room_id() {
    let world = world().await;
    let uri = "/api/v1/catalogs/main/coordination/rooms/outage-review";
    let (_, before) = get(&world.test, &world.alice_key, uri).await;
    let (catalog, db) = main_store(&world.test).await;
    let old: i64 = sqlx::query_scalar("SELECT id FROM coord_rooms WHERE name = 'outage-review'")
        .fetch_one(db.executor())
        .await
        .expect("the room");
    assert!(rooms::archive(&db, catalog, old, Utc::now())
        .await
        .expect("archive"));
    room(&world.test, "outage-review", "again", None, &world.alice).await;
    let (_, after) = get(&world.test, &world.alice_key, uri).await;
    assert_eq!(before["room_id"], old);
    assert_ne!(after["room_id"], before["room_id"], "{after}");
    assert_eq!(after["messages"], serde_json::json!([]));
}
