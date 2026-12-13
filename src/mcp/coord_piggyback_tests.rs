//! Task 9 of milestone 24: the coordination notice appended to tool results,
//! through real MCP sessions over a loopback socket (`http::serve`), plus the
//! call tracker that says which catalogs a call resolved.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::Utc;
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use super::*;
use crate::config::Config;
use crate::coord::session::{digest_by_id, Caller, CREDENTIAL_DOMAIN};
use crate::labels::DisplayName;
use crate::mcp::testing::{
    app_with_metrics, context, principal_as, render, sample_of, writer, McpProbe, StatelessProbe,
    TestApp,
};
use crate::store::audit::AuditActor;
use crate::store::coord::messages::{self, MentionTarget, NewMessage};
use crate::store::coord::{rooms, sessions};
use crate::store::keys::{self, Access, Grants, NewKey};
use crate::store::users::{self, NewUser};

/// The longest any wait in these tests may take.
const LIMIT: Duration = Duration::from_secs(60);

/// Text that must never appear in a notice: a message body and a status.
const BODY_SENTINEL: &str = "zq-body-sentinel-51c7";
const STATUS_SENTINEL: &str = "zq-status-sentinel-9d02";

/// The histogram series that counts piggyback lookups.
const LOOKUPS: &str = "okf_coord_piggyback_duration_seconds_count";

/// Backends of this test's own databases that wait on a heavyweight lock.
/// The suite shares one Postgres server, so an unscoped count also sees other
/// tests' lock waiters and fails at random under load (issue #1606).
/// `concat!` builds the SQL at compile time, like a Python string literal
/// joined from parts, so the scope comes from the shared `own_databases!`.
const LOCK_WAITERS_HERE: &str = concat!(
    "SELECT count(*) FROM pg_stat_activity WHERE ",
    crate::test_locks::own_databases!("datname"),
    " AND wait_event_type = 'Lock' AND pid <> pg_backend_pid()"
);

/// A config with coordination on.
fn enabled() -> Config {
    let mut config = Config::default();
    config.coordination.enabled = true;
    config
}

/// A served app and the means to stop it.
struct World {
    test: TestApp,
    registry: prometheus::Registry,
    endpoint: String,
    shutdown: CancellationToken,
    server: tokio::task::JoinHandle<std::io::Result<()>>,
}

/// A person with a key and one MCP connection.
struct Agent {
    name: String,
    user_id: String,
    key: String,
    /// The key's `api_keys.id`, which the coordination identity digests.
    key_id: String,
    probe: McpProbe,
}

impl World {
    /// Serves an app holding one catalog per name under `config`.
    async fn start(config: Config, catalogs: &[&str]) -> Self {
        let files: &[(&str, &str)] = &[(
            "a.md",
            "---\ntype: Note\ntitle: Alpha\n---\n# Alpha\nText.\n",
        )];
        let seeded: Vec<(&str, &[(&str, &str)])> =
            catalogs.iter().map(|name| (*name, files)).collect();
        let (test, registry) = app_with_metrics(&seeded, config).await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let endpoint = format!("http://{}/mcp", listener.local_addr().expect("address"));
        let shutdown = CancellationToken::new();
        let server = tokio::spawn(crate::http::serve_with(
            Arc::clone(&test.app),
            listener,
            shutdown.clone(),
            crate::http::ServeOptions::NO_WORKER,
        ));
        Self {
            test,
            registry,
            endpoint,
            shutdown,
            server,
        }
    }

    /// Creates user `name` with a write key granted `catalogs`, and opens a
    /// connection for them.
    async fn agent(&self, name: &str, catalogs: &[&str]) -> Agent {
        let (user_id, created) = self.person(name, catalogs).await;
        let probe = McpProbe::open(&self.endpoint, &created.key).await;
        Agent {
            name: name.to_string(),
            user_id,
            key: created.key,
            key_id: created.id,
            probe,
        }
    }

    /// Creates user `name` with a write key granted `catalogs`.
    ///
    /// # Returns
    /// The user's id and the key, with its id.
    async fn person(&self, name: &str, catalogs: &[&str]) -> (String, keys::CreatedKey) {
        let record = users::create(
            self.test.app.accounts().executor(),
            &NewUser {
                name,
                display_name: &DisplayName::default(),
            },
            &AuditActor::cli(),
            Utc::now(),
        )
        .await
        .expect("create the user");
        let granted: Vec<String> = catalogs.iter().map(ToString::to_string).collect();
        let key = keys::create_with_id(
            self.test.app.accounts().executor(),
            &NewKey {
                name: &format!("{name}-key"),
                access: Access::Write,
                maintenance_report: false,
                grants: Grants::Catalogs(&granted),
                default_catalog: None,
                actor: name,
                user: name,
                self_issued: false,
                expires_at: None,
                levels: &[],
            },
            &AuditActor::cli(),
            Utc::now(),
        )
        .await
        .expect("create a key");
        (record.id, key)
    }

    /// A second connection of the same person.
    async fn reconnect(&self, agent: &Agent) -> McpProbe {
        McpProbe::open(&self.endpoint, &agent.key).await
    }

    /// The store handle and id of catalog `name`.
    async fn store_of(&self, name: &str) -> (crate::stores::CatalogDb, i64) {
        let state = self
            .test
            .app
            .catalog(name)
            .await
            .expect("load")
            .expect("the catalog");
        let db = self
            .test
            .app
            .store_db(state.store())
            .await
            .expect("the store");
        (db, state.id())
    }

    /// Stops the server and waits for it, bounded.
    async fn stop(self) {
        self.shutdown.cancel();
        tokio::time::timeout(Duration::from_secs(30), self.server)
            .await
            .expect("the server stops")
            .expect("the server task")
            .expect("the server returns");
    }

    /// How many piggyback lookups have been recorded.
    fn lookups(&self) -> f64 {
        sample_of(&render(&self.registry), LOOKUPS).unwrap_or(0.0)
    }

    /// The mention watermark of `user`'s sessions in `catalog`.
    async fn noticed_mentions(&self, catalog: &str, user_id: &str) -> Vec<i64> {
        let (db, id) = self.store_of(catalog).await;
        sqlx::query_scalar(
            "SELECT noticed_mention_id FROM catalog.coord_sessions \
             WHERE catalog_id = $1 AND user_id = $2 ORDER BY id",
        )
        .bind(id)
        .bind(user_id)
        .fetch_all(db.executor())
        .await
        .expect("read the watermark")
    }
}

impl Agent {
    /// Calls `tool`, bounded.
    async fn call(&self, tool: &str, arguments: Value) -> Value {
        tokio::time::timeout(LIMIT, self.probe.call(tool, arguments))
            .await
            .unwrap_or_else(|_| panic!("{} timed out calling {tool}", self.name))
    }

    /// `set_status` in `catalog`.
    async fn status(&self, catalog: &str, status: &str) -> Value {
        self.call(
            "set_status",
            json!({"catalog": catalog, "status": status, "label": self.name}),
        )
        .await
    }

    /// An ordinary tool call: `search` over `catalogs`.
    async fn search(&self, catalogs: &[&str]) -> Value {
        self.call("search", json!({"query": "alpha", "catalogs": catalogs}))
            .await
    }
}

/// Every text block of a tool answer.
fn blocks(answer: &Value) -> Vec<String> {
    answer["result"]["content"]
        .as_array()
        .unwrap_or_else(|| panic!("no content in {answer}"))
        .iter()
        .filter_map(|block| block["text"].as_str().map(str::to_string))
        .collect()
}

/// The coordination notices an answer carries.
fn notices(answer: &Value) -> Vec<String> {
    blocks(answer)
        .into_iter()
        .filter(|text| text.starts_with("Coordination ("))
        .collect()
}

/// Panics unless `answer` is a success.
fn assert_ok(answer: &Value) {
    assert_eq!(answer["result"]["isError"], false, "{answer}");
}

/// In catalog `catalog`, alice creates room `room` and bob joins it; then
/// alice posts a message that mentions bob. Bob has not been told yet.
async fn alice_mentions_bob(alice: &Agent, bob: &Agent, catalog: &str, room: &str) {
    assert_ok(&alice.status(catalog, STATUS_SENTINEL).await);
    assert_ok(
        &alice
            .call("create_room", json!({"catalog": catalog, "name": room}))
            .await,
    );
    assert_ok(&bob.status(catalog, "reading").await);
    assert_ok(
        &bob.call("join_room", json!({"catalog": catalog, "room": room}))
            .await,
    );
    let posted = alice
        .call(
            "post",
            json!({"catalog": catalog, "room": room, "body": BODY_SENTINEL,
                   "mentions": [{"user": bob.name}]}),
        )
        .await;
    assert_ok(&posted);
    assert_eq!(posted["result"]["structuredContent"]["notified"], 1);
}

/// Stores bob's session (bound to his connection), a room, and a message from
/// alice that mentions bob, directly in the store, so a server with
/// coordination off has the rows an earlier enabled period would have left.
async fn seed_pending_mention(world: &World, catalog: &str, alice: &Agent, bob: &Agent) {
    let (db, id) = world.store_of(catalog).await;
    let now = Utc::now();
    let mut tx = db.begin().await.expect("begin");
    let bob_session = Caller {
        user_id: bob.user_id.clone(),
        credential: digest_by_id(&bob.key_id),
        explicit: None,
        transport: Some(digest_token("session", bob.probe.session())),
        default_label: None,
    };
    sessions::touch(&mut tx, id, &bob_session, Some("bob"), None, now)
        .await
        .expect("bob's session");
    let alice_session = Caller {
        user_id: alice.user_id.clone(),
        credential: digest_by_id(&alice.key_id),
        explicit: Some("alice-key".to_string()),
        transport: None,
        default_label: None,
    };
    let author = sessions::touch(&mut tx, id, &alice_session, Some("alice"), None, now)
        .await
        .expect("alice's session");
    tx.commit().await.expect("commit");
    let room = rooms::create(
        &db,
        id,
        &rooms::NewRoom {
            name: "outage-review",
            topic: "",
            concept_path: None,
            created_by: &alice.user_id,
        },
        200,
        now,
    )
    .await
    .expect("the room");
    assert!(rooms::join(&db, id, room, &bob.user_id, now)
        .await
        .expect("bob joins"));
    let mention = [MentionTarget {
        user_id: bob.user_id.clone(),
        session_id: None,
    }];
    messages::insert(
        &db,
        id,
        &NewMessage {
            room_id: room,
            author_user_id: &alice.user_id,
            author_session_id: author,
            body: BODY_SENTINEL,
            mentions: &mention,
        },
        now,
    )
    .await
    .expect("post")
    .expect("alice is a member");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_mention_is_announced_once_on_the_next_tool_call() {
    let world = World::start(enabled(), &["pg"]).await;
    let alice = world.agent("alice", &["pg"]).await;
    let bob = world.agent("bob", &["pg"]).await;
    alice_mentions_bob(&alice, &bob, "pg", "outage-review").await;

    let first = bob.search(&["pg"]).await;
    let second = bob.search(&["pg"]).await;

    assert_ok(&first);
    assert_eq!(
        notices(&first),
        vec!["Coordination (pg): 1 mention from alice in outage-review \
             (call `inbox`, then tell your user); 1 unread in 1 room."
            .to_string()]
    );
    assert!(notices(&second).is_empty(), "{second}");
    world.stop().await;
}

/// Calls `tool` over a stateless connection, bounded.
async fn stateless_call(probe: &StatelessProbe, tool: &str, arguments: Value) -> Value {
    tokio::time::timeout(LIMIT, probe.call(tool, arguments))
        .await
        .unwrap_or_else(|_| panic!("the stateless client timed out calling {tool}"))
}

/// Issue #1613: a client on MCP 2026-07-28 has no `Mcp-Session-Id`. Its
/// coordination calls need no `session` argument (the credential keys its
/// session), and an ordinary call after a mention carries the notice once.
#[tokio::test(flavor = "multi_thread")]
async fn a_stateless_client_needs_no_session_and_gets_its_notice_once() {
    let world = World::start(enabled(), &["pg"]).await;
    let alice = world.agent("alice", &["pg"]).await;
    let (_, bob_key) = world.person("bob", &["pg"]).await;
    let bob_key = bob_key.key;
    let bob = StatelessProbe::new(&world.endpoint, &bob_key);
    assert_ok(&alice.status("pg", "drafting").await);
    assert_ok(
        &alice
            .call(
                "create_room",
                json!({"catalog": "pg", "name": "outage-review"}),
            )
            .await,
    );

    let status = stateless_call(
        &bob,
        "set_status",
        json!({"catalog": "pg", "status": "reading", "label": "bob"}),
    )
    .await;
    assert_ok(&status);
    assert_ok(
        &stateless_call(
            &bob,
            "join_room",
            json!({"catalog": "pg", "room": "outage-review"}),
        )
        .await,
    );
    let posted = alice
        .call(
            "post",
            json!({"catalog": "pg", "room": "outage-review", "body": "ping",
                   "mentions": [{"user": "bob"}]}),
        )
        .await;
    assert_ok(&posted);
    assert_eq!(posted["result"]["structuredContent"]["notified"], 1);
    let search = json!({"query": "alpha", "catalogs": ["pg"]});
    let first = stateless_call(&bob, "search", search.clone()).await;
    let second = stateless_call(&bob, "search", search).await;

    assert_ok(&first);
    assert_eq!(notices(&first).len(), 1, "{first}");
    assert!(
        notices(&first)[0].contains("1 mention from alice in outage-review"),
        "{first}"
    );
    assert_ok(&second);
    assert!(notices(&second).is_empty(), "{second}");
    world.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_explicit_session_gets_notices_on_ordinary_tool_calls() {
    let world = World::start(enabled(), &["pg"]).await;
    let alice = world.agent("alice", &["pg"]).await;
    let bob = world.agent("bob", &["pg"]).await;
    assert_ok(&alice.status("pg", "drafting").await);
    assert_ok(
        &alice
            .call(
                "create_room",
                json!({"catalog": "pg", "name": "outage-review"}),
            )
            .await,
    );
    // Bob keys his session explicitly; `search` carries no `session`
    // argument, so only the connection binding links it to the session.
    assert_ok(
        &bob.call(
            "set_status",
            json!({"catalog": "pg", "session": "bob-laptop", "status": "reading"}),
        )
        .await,
    );
    assert_ok(
        &bob.call(
            "join_room",
            json!({"catalog": "pg", "session": "bob-laptop", "room": "outage-review"}),
        )
        .await,
    );
    assert_ok(
        &alice
            .call(
                "post",
                json!({"catalog": "pg", "room": "outage-review", "body": "ping",
                       "mentions": [{"user": "bob"}]}),
            )
            .await,
    );

    let answer = bob.search(&["pg"]).await;

    assert_eq!(notices(&answer).len(), 1, "{answer}");
    assert!(notices(&answer)[0].contains("1 mention from alice in outage-review"));
    world.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn no_notice_without_a_session_and_no_session_is_created() {
    let world = World::start(enabled(), &["pg"]).await;
    let alice = world.agent("alice", &["pg"]).await;
    let bob = world.agent("bob", &["pg"]).await;
    let carol = world.agent("carol", &["pg"]).await;
    alice_mentions_bob(&alice, &bob, "pg", "outage-review").await;

    let answer = carol.search(&["pg"]).await;

    assert_ok(&answer);
    assert!(notices(&answer).is_empty(), "{answer}");
    assert_eq!(blocks(&answer).len(), 1, "{answer}");
    let (db, id) = world.store_of("pg").await;
    let carol_rows: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM catalog.coord_sessions WHERE catalog_id = $1 AND user_id = $2",
    )
    .bind(id)
    .bind(&carol.user_id)
    .fetch_one(db.executor())
    .await
    .expect("count");
    assert_eq!(carol_rows, 0, "a lookup created a session");
    world.stop().await;
}

#[test]
fn the_recipient_is_keyed_by_the_session_header_else_by_the_credential() {
    let with_header = |header: Option<&str>| {
        let mut request = axum::http::Request::builder().uri("/mcp");
        if let Some(value) = header {
            request = request.header(crate::selection::SESSION_HEADER, value);
        }
        request.body(()).expect("a request").into_parts().0
    };
    let mut user = (*principal_as("k", Access::Read, &[], None)).clone();
    user.user_id = Some("u1".to_string());
    let mut other_key = user.clone();
    other_key.key_id = "k2".to_string();
    let mut legacy = user.clone();
    legacy.user_id = None;

    let got =
        piggyback::recipient(Some(&user), Some(&with_header(Some("raw-id")))).expect("a recipient");
    let stateless =
        piggyback::recipient(Some(&user), Some(&with_header(None))).expect("a recipient");

    // A header: its digest, unchanged.
    assert_eq!(got.user_id, "u1");
    assert_eq!(got.explicit, None);
    assert_eq!(got.transport, Some(digest_token("session", "raw-id")));
    assert!(!format!("{got:?}").contains("raw-id"));
    // No header (MCP 2026-07-28): the credential's digest, issue #1613.
    let credential = Some(digest_token(CREDENTIAL_DOMAIN, "k"));
    assert_eq!(stateless.user_id, "u1");
    assert_eq!(stateless.explicit, None);
    assert_eq!(stateless.transport, credential);
    assert_ne!(stateless.transport, got.transport);
    assert_eq!(
        piggyback::recipient(Some(&user), None).map(|caller| caller.transport),
        Some(credential.clone())
    );
    assert_ne!(
        piggyback::recipient(Some(&other_key), Some(&with_header(None)))
            .map(|caller| caller.transport),
        Some(credential),
        "another credential, another key"
    );
    // No user, or no credential: nobody.
    assert_eq!(
        piggyback::recipient(Some(&legacy), Some(&with_header(Some("raw-id")))),
        None
    );
    assert_eq!(
        piggyback::recipient(Some(&legacy), Some(&with_header(None))),
        None
    );
    assert_eq!(
        piggyback::recipient(None, Some(&with_header(Some("x")))),
        None
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_notice_names_people_and_rooms_but_never_message_text() {
    let world = World::start(enabled(), &["pg"]).await;
    let alice = world.agent("alice", &["pg"]).await;
    let bob = world.agent("bob", &["pg"]).await;
    alice_mentions_bob(&alice, &bob, "pg", "outage-review").await;

    let answer = bob.search(&["pg"]).await;

    let notice = notices(&answer).join("\n");
    assert!(
        notice.contains("alice") && notice.contains("outage-review"),
        "{notice}"
    );
    for secret in [BODY_SENTINEL, STATUS_SENTINEL] {
        assert!(!notice.contains(secret), "{notice}");
        // Not in any other block either: the notice is the only addition.
        assert_eq!(
            blocks(&answer)
                .iter()
                .filter(|b| b.contains(secret))
                .count(),
            0
        );
    }
    world.stop().await;
}

/// The `outputSchema` of `tool` in a `tools/list` answer.
fn listed_schema(listed: &Value, tool: &str) -> Value {
    listed["result"]["tools"]
        .as_array()
        .unwrap_or_else(|| panic!("no tools in {listed}"))
        .iter()
        .find(|entry| entry["name"] == tool)
        .unwrap_or_else(|| panic!("{tool} is not listed"))["outputSchema"]
        .clone()
}

/// Panics unless `structured` fits `schema` as far as this test can check
/// without a JSON Schema library: an object whose every key the schema
/// declares (the schemas allow no other key to be assumed) and which holds
/// every `required` key.
fn assert_fits_schema(structured: &Value, schema: &Value) {
    let object = structured.as_object().expect("an object result");
    let properties = schema["properties"]
        .as_object()
        .expect("declared properties");
    for key in object.keys() {
        assert!(properties.contains_key(key), "{key} is not in the schema");
    }
    for key in schema["required"].as_array().into_iter().flatten() {
        let key = key.as_str().expect("a key name");
        assert!(object.contains_key(key), "{key} is required");
    }
    if let Some(lines) = object.get("coordination") {
        assert_eq!(properties["coordination"]["type"], "array");
        assert_eq!(properties["coordination"]["items"]["type"], "string");
        assert!(lines
            .as_array()
            .expect("an array")
            .iter()
            .all(Value::is_string));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_notice_is_in_the_text_and_in_structured_content() {
    let world = World::start(enabled(), &["pg"]).await;
    let alice = world.agent("alice", &["pg"]).await;
    let bob = world.agent("bob", &["pg"]).await;
    alice_mentions_bob(&alice, &bob, "pg", "outage-review").await;

    let with = bob.search(&["pg"]).await;
    let without = bob.search(&["pg"]).await;

    let (with_blocks, without_blocks) = (blocks(&with), blocks(&without));
    assert_eq!(with_blocks.len(), without_blocks.len() + 1);
    assert_eq!(
        with_blocks[0], without_blocks[0],
        "the tool's own block comes first"
    );
    assert!(with_blocks
        .last()
        .expect("a block")
        .starts_with("Coordination ("));
    // The same lines, in the same order, reach a client that shows only
    // the structured part (Claude Code).
    let structured = &with["result"]["structuredContent"];
    assert_eq!(structured["coordination"], json!(notices(&with)), "{with}");
    let mut stripped = structured.clone();
    stripped
        .as_object_mut()
        .expect("an object")
        .remove("coordination");
    assert_eq!(stripped, without["result"]["structuredContent"]);
    // A call with nothing to announce has no key at all.
    assert!(without["result"]["structuredContent"]
        .get("coordination")
        .is_none());
    // The result fits the schema the server lists for the tool.
    let listed = bob.probe.request("tools/list", json!({})).await;
    assert_fits_schema(structured, &listed_schema(&listed, "search"));
    world.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn every_listed_schema_declares_coordination_only_while_it_is_enabled() {
    let on = World::start(enabled(), &["pg"]).await;
    let off = World::start(Config::default(), &["pg"]).await;
    let on_agent = on.agent("alice", &["pg"]).await;
    let off_agent = off.agent("alice", &["pg"]).await;

    let listed_on = on_agent.probe.request("tools/list", json!({})).await;
    let listed_off = off_agent.probe.request("tools/list", json!({})).await;

    let tools_on = listed_on["result"]["tools"].as_array().expect("tools");
    let tools_off = listed_off["result"]["tools"].as_array().expect("tools");
    assert!(!tools_on.is_empty() && !tools_off.is_empty());
    for tool in tools_on {
        let name = tool["name"].as_str().expect("a name");
        let declared = &tool["outputSchema"]["properties"]["coordination"];
        assert_eq!(declared["type"], "array", "{name}");
        assert_eq!(declared["items"]["type"], "string", "{name}");
        assert!(
            !tool["outputSchema"]["required"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|key| key == "coordination"),
            "{name} requires coordination"
        );
        assert_ne!(
            tool["outputSchema"]["additionalProperties"],
            json!(false),
            "{name} would refuse the key"
        );
    }
    for tool in tools_off {
        assert!(
            tool["outputSchema"]["properties"]
                .get("coordination")
                .is_none(),
            "{} lists coordination while it is off",
            tool["name"]
        );
    }
    on.stop().await;
    off.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failing_or_slow_piggyback_does_not_fail_the_tool_call() {
    let world = World::start(enabled(), &["pg"]).await;
    let alice = world.agent("alice", &["pg"]).await;
    let bob = world.agent("bob", &["pg"]).await;
    alice_mentions_bob(&alice, &bob, "pg", "outage-review").await;
    let (db, _) = world.store_of("pg").await;

    // Slow: another transaction holds the sessions table.
    let mut holder = db.begin().await.expect("begin");
    sqlx::query("LOCK TABLE catalog.coord_sessions IN ACCESS EXCLUSIVE MODE")
        .execute(&mut holder)
        .await
        .expect("lock");
    let started = Instant::now();
    let slow = bob.search(&["pg"]).await;
    let took = started.elapsed();
    // No statement is left waiting on the lock: the database gave up itself.
    let mut waiting = 1_i64;
    let mut conn = db.acquire().await.expect("a connection");
    for _ in 0..30 {
        waiting = sqlx::query_scalar(LOCK_WAITERS_HERE)
            .fetch_one(&mut conn)
            .await
            .expect("activity");
        if waiting == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    drop(conn);
    holder.rollback().await.expect("release");

    assert_ok(&slow);
    assert!(notices(&slow).is_empty(), "{slow}");
    assert!(took < Duration::from_secs(5), "the call took {took:?}");
    assert_eq!(
        waiting, 0,
        "a notice statement is still waiting on the lock"
    );
    // The attempt announced nothing, so the next call still carries it.
    let after = bob.search(&["pg"]).await;
    assert_eq!(notices(&after).len(), 1, "{after}");

    // Failing: the table is gone, which is an error inside the lookup.
    alice
        .call(
            "post",
            json!({"catalog": "pg", "room": "outage-review", "body": "again",
                   "mentions": [{"user": "bob"}]}),
        )
        .await;
    sqlx::query("ALTER TABLE catalog.coord_sessions RENAME TO coord_sessions_gone")
        .execute(db.executor())
        .await
        .expect("rename");
    let failing = bob.search(&["pg"]).await;
    sqlx::query("ALTER TABLE catalog.coord_sessions_gone RENAME TO coord_sessions")
        .execute(db.executor())
        .await
        .expect("rename back");

    assert_ok(&failing);
    assert!(notices(&failing).is_empty(), "{failing}");
    assert_eq!(blocks(&failing).len(), 1);
    world.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn errors_get_no_notice() {
    let world = World::start(enabled(), &["pg"]).await;
    let alice = world.agent("alice", &["pg"]).await;
    let bob = world.agent("bob", &["pg"]).await;
    alice_mentions_bob(&alice, &bob, "pg", "outage-review").await;

    let failed = bob
        .call(
            "get_concept",
            json!({"path": "/no-such.md", "catalog": "pg"}),
        )
        .await;
    let later = bob.search(&["pg"]).await;

    assert_eq!(failed["result"]["isError"], true, "{failed}");
    assert!(notices(&failed).is_empty(), "{failed}");
    assert!(failed["result"]["structuredContent"]
        .get("coordination")
        .is_none());
    // The failed call announced nothing, so the notice was still waiting.
    assert_eq!(notices(&later).len(), 1, "{later}");
    world.stop().await;
}

/// With the sessions table locked, the first catalog's lookup uses most of the
/// shared budget; the second must run on what is left (bounded at the
/// database by the remaining time), so no statement outlives the call.
#[tokio::test(flavor = "multi_thread")]
async fn a_late_catalog_is_bounded_by_the_time_left_in_the_budget() {
    let names = ["pg1", "pg2"];
    let world = World::start(enabled(), &names).await;
    let alice = world.agent("alice", &names).await;
    let bob = world.agent("bob", &names).await;
    for catalog in names {
        alice_mentions_bob(&alice, &bob, catalog, "outage-review").await;
    }
    let (db, _) = world.store_of("pg1").await;
    let mut holder = db.begin().await.expect("begin");
    sqlx::query("LOCK TABLE catalog.coord_sessions IN ACCESS EXCLUSIVE MODE")
        .execute(&mut holder)
        .await
        .expect("lock");

    let blocked = bob.search(&names).await;
    // Both lookups queue on the lock; each statement must have given up by
    // itself within the call's budget plus a little slack.
    tokio::time::sleep(Duration::from_millis(400)).await;
    let waiting: i64 = sqlx::query_scalar(LOCK_WAITERS_HERE)
        .fetch_one(db.executor())
        .await
        .expect("activity");
    holder.rollback().await.expect("release");

    assert_ok(&blocked);
    assert!(notices(&blocked).is_empty(), "{blocked}");
    assert_eq!(waiting, 0, "a notice statement outlived the call's budget");
    let after = bob.search(&names).await;
    assert_eq!(notices(&after).len(), 2, "{after}");
    world.stop().await;
}

/// A tool that only lists catalogs resolves them without admitting the
/// caller to their contents (after an unlock expires, say). It must read
/// nothing and advance no watermark, while the contents stay refused.
#[tokio::test(flavor = "multi_thread")]
async fn a_catalog_resolved_without_content_admission_gets_no_notice_and_no_watermark_move() {
    let world = World::start(enabled(), &["pg"]).await;
    let alice = world.agent("alice", &["pg"]).await;
    let bob = world.agent("bob", &["pg"]).await;
    // Bob's session exists and a mention waits, from the time contents were open.
    alice_mentions_bob(&alice, &bob, "pg", "outage-review").await;
    let before = world.noticed_mentions("pg", &bob.user_id).await;
    // The catalogs now need an unlock that bob (a plain user) does not hold.
    crate::mcp::testing::require_unlock(&world.test).await;

    let listed = bob.call("list_catalogs", json!({})).await;
    let refused = bob.call("inbox", json!({"catalog": "pg"})).await;
    let after = world.noticed_mentions("pg", &bob.user_id).await;

    assert_ok(&listed);
    assert!(notices(&listed).is_empty(), "{listed}");
    assert_eq!(before, after, "no watermark moved");
    assert_eq!(refused["result"]["isError"], true, "{refused}");
    assert!(notices(&refused).is_empty());
    // Open again, the mention was still waiting: nothing was consumed.
    crate::mcp::testing::set_require_unlock(&world.test, false).await;
    let open = bob.search(&["pg"]).await;
    assert_eq!(notices(&open).len(), 1, "{open}");
    world.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_multi_catalog_call_announces_for_each_resolved_catalog_up_to_three() {
    let names = ["pg1", "pg2", "pg3", "pg4"];
    let world = World::start(enabled(), &names).await;
    let alice = world.agent("alice", &names).await;
    let bob = world.agent("bob", &names).await;
    for catalog in names {
        alice_mentions_bob(&alice, &bob, catalog, "outage-review").await;
    }

    let all = bob.search(&names).await;

    assert_ok(&all);
    let lines = notices(&all);
    assert_eq!(lines.len(), 3, "{all}");
    let announced: Vec<&str> = names
        .iter()
        .copied()
        .filter(|name| {
            lines
                .iter()
                .any(|line| line.starts_with(&format!("Coordination ({name}):")))
        })
        .collect();
    assert_eq!(announced.len(), 3, "{lines:?}");
    // The fourth catalog is announced when a call resolves it alone.
    let left = names
        .iter()
        .copied()
        .find(|name| !announced.contains(name))
        .expect("one catalog is left");
    let alone = bob.search(&[left]).await;
    assert_eq!(notices(&alone).len(), 1, "{alone}");
    assert!(notices(&alone)[0].starts_with(&format!("Coordination ({left}):")));
    world.stop().await;
}

/// The tracker records a bounded, deduplicated list in resolution order and
/// leaves the `okf.catalog` label as it was.
#[tokio::test(flavor = "multi_thread")]
async fn the_okf_catalog_attribute_is_unchanged_by_the_resolved_list() {
    let files: &[(&str, &str)] = &[("a.md", "---\ntype: Note\ntitle: A\n---\n# A\n")];
    let (test, _registry) = app_with_metrics(
        &[
            ("pg1", files),
            ("pg2", files),
            ("pg3", files),
            ("pg4", files),
        ],
        enabled(),
    )
    .await;
    let ctx = context(&test, principal_as("k", Access::Read, &[], None), None);
    let one = Arc::new(Mutex::new(CatalogSeen::default()));
    let many = Arc::new(Mutex::new(CatalogSeen::default()));

    TOOL_CATALOG
        .scope(Arc::clone(&one), async {
            ctx.state("pg1").await.expect("pg1");
            ctx.state("pg1").await.expect("pg1 again");
        })
        .await;
    TOOL_CATALOG
        .scope(Arc::clone(&many), async {
            for name in ["pg2", "pg1", "pg2", "pg4", "pg3"] {
                ctx.state(name).await.expect("a catalog");
            }
        })
        .await;

    let one = one.lock().expect("lock");
    assert_eq!(one.label(), "pg1");
    assert_eq!(one.resolved.len(), 1);
    assert_eq!(one.resolved[0].name, "pg1");
    let many = many.lock().expect("lock");
    assert_eq!(many.label(), crate::store::catalogs::CATALOG_LABEL_MULTIPLE);
    let order: Vec<&str> = many.resolved.iter().map(|r| r.name.as_str()).collect();
    assert_eq!(order, ["pg2", "pg1", "pg4"], "three distinct, in order");
    let ids: std::collections::HashSet<i64> = many.resolved.iter().map(|r| r.id).collect();
    assert_eq!(ids.len(), 3);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_changeset_handle_tool_delivers_a_pending_notice() {
    let world = World::start(enabled(), &["pg"]).await;
    let alice = world.agent("alice", &["pg"]).await;
    let bob = world.agent("bob", &["pg"]).await;
    alice_mentions_bob(&alice, &bob, "pg", "outage-review").await;
    // Opening the changeset resolves the catalog and so announces first.
    let opened = bob.call("open_changeset", json!({"catalog": "pg"})).await;
    assert_ok(&opened);
    let handle = opened["result"]["structuredContent"]["changeset"]
        .as_str()
        .expect("a handle")
        .to_string();
    assert_eq!(notices(&opened).len(), 1, "{opened}");
    assert_ok(
        &alice
            .call(
                "post",
                json!({"catalog": "pg", "room": "outage-review", "body": "more",
                       "mentions": [{"user": "bob"}]}),
            )
            .await,
    );

    let pending = bob
        .call("pending_changes", json!({"changeset": handle}))
        .await;

    assert_ok(&pending);
    assert_eq!(notices(&pending).len(), 1, "{pending}");
    assert!(notices(&pending)[0].contains("1 mention from alice"));
    world.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_strangers_changeset_handle_records_no_catalog_and_no_notice() {
    let world = World::start(enabled(), &["pg"]).await;
    let alice = world.agent("alice", &["pg"]).await;
    let bob = world.agent("bob", &["pg"]).await;
    let carol = world.agent("carol", &["pg"]).await;
    alice_mentions_bob(&alice, &bob, "pg", "outage-review").await;
    // Carol has a session and a mention waiting, so only the refusal keeps
    // a notice from her.
    assert_ok(&carol.status("pg", "idle").await);
    assert_ok(
        &carol
            .call(
                "join_room",
                json!({"catalog": "pg", "room": "outage-review"}),
            )
            .await,
    );
    assert_ok(
        &alice
            .call(
                "post",
                json!({"catalog": "pg", "room": "outage-review", "body": "x",
                       "mentions": [{"user": "carol"}]}),
            )
            .await,
    );
    let opened = bob.call("open_changeset", json!({"catalog": "pg"})).await;
    let handle = opened["result"]["structuredContent"]["changeset"]
        .as_str()
        .expect("a handle")
        .to_string();

    let refused = carol
        .call("pending_changes", json!({"changeset": handle}))
        .await;
    // The tracker itself, for the same refusal: nothing is recorded.
    let owner = writer(&world.test, "owner-key", "pg").await;
    let own_handle = crate::mcp::testing::open(&owner).await;
    let stranger = context(
        &world.test,
        principal_as("stranger-key", Access::Write, &[], Some("pg")),
        None,
    );
    let seen = Arc::new(Mutex::new(CatalogSeen::default()));
    let outcome = TOOL_CATALOG
        .scope(Arc::clone(&seen), async {
            crate::mcp::changesets::pending_changes(
                &stranger,
                crate::mcp::changesets::PendingParams {
                    changeset: own_handle.clone(),
                },
            )
            .await
        })
        .await;
    let owned = Arc::new(Mutex::new(CatalogSeen::default()));
    TOOL_CATALOG
        .scope(Arc::clone(&owned), async {
            crate::mcp::changesets::pending_changes(
                &owner,
                crate::mcp::changesets::PendingParams {
                    changeset: own_handle,
                },
            )
            .await
            .expect("the owner may look");
        })
        .await;

    assert_eq!(refused["result"]["isError"], true, "{refused}");
    assert_eq!(
        refused["result"]["structuredContent"]["error"], "UnknownChangeset",
        "{refused}"
    );
    assert!(notices(&refused).is_empty(), "{refused}");
    assert_eq!(outcome.expect_err("refused").kind(), "UnknownChangeset");
    assert!(seen.lock().expect("lock").resolved.is_empty());
    assert_eq!(seen.lock().expect("lock").label(), "(none)");
    assert_eq!(owned.lock().expect("lock").resolved.len(), 1);
    world.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_mention_is_announced_on_a_following_who_or_set_status() {
    let world = World::start(enabled(), &["pg"]).await;
    let alice = world.agent("alice", &["pg"]).await;
    let bob = world.agent("bob", &["pg"]).await;
    alice_mentions_bob(&alice, &bob, "pg", "outage-review").await;

    let who = bob.call("who", json!({"catalog": "pg"})).await;
    assert_ok(
        &alice
            .call(
                "post",
                json!({"catalog": "pg", "room": "outage-review", "body": "again",
                       "mentions": [{"user": "bob"}]}),
            )
            .await,
    );
    let status = bob.status("pg", "still reading").await;

    assert_eq!(notices(&who).len(), 1, "{who}");
    assert_eq!(notices(&status).len(), 1, "{status}");
    assert!(notices(&status)[0].contains("1 mention from alice"));
    world.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn inbox_gets_no_piggyback_notice() {
    let world = World::start(enabled(), &["pg"]).await;
    let alice = world.agent("alice", &["pg"]).await;
    let bob = world.agent("bob", &["pg"]).await;
    alice_mentions_bob(&alice, &bob, "pg", "outage-review").await;
    let before = world.lookups();

    let inbox = bob.call("inbox", json!({"catalog": "pg"})).await;

    assert_ok(&inbox);
    assert!(notices(&inbox).is_empty(), "{inbox}");
    assert_eq!(
        inbox["result"]["structuredContent"]["mentions"]
            .as_array()
            .map(Vec::len),
        Some(1),
        "{inbox}"
    );
    assert_eq!(world.lookups(), before, "inbox ran a piggyback lookup");
    world.stop().await;
}

/// The one text item of a `hook_notice` answer, parsed; panics unless the
/// answer has exactly one content item and its JSON equals `structuredContent`.
fn hook_output(answer: &Value) -> Value {
    assert_ok(answer);
    let content = answer["result"]["content"].as_array().expect("content");
    assert_eq!(content.len(), 1, "{answer}");
    let text = content[0]["text"].as_str().expect("a text item");
    let parsed: Value = serde_json::from_str(text).expect("the text is JSON");
    assert_eq!(parsed, answer["result"]["structuredContent"], "{answer}");
    parsed
}

#[tokio::test(flavor = "multi_thread")]
async fn hook_notice_gives_the_hook_shape_once_and_moves_the_watermark() {
    let world = World::start(enabled(), &["pg"]).await;
    let alice = world.agent("alice", &["pg"]).await;
    let bob = world.agent("bob", &["pg"]).await;
    alice_mentions_bob(&alice, &bob, "pg", "outage-review").await;

    let first = bob
        .call(
            "hook_notice",
            json!({"event": "UserPromptSubmit", "catalog": "pg"}),
        )
        .await;
    let second = bob
        .call(
            "hook_notice",
            json!({"event": "PostToolUse", "catalog": "pg"}),
        )
        .await;
    let ordinary = bob.search(&["pg"]).await;

    // Exactly the documented hook shape, with the event as named.
    assert_eq!(
        hook_output(&first),
        json!({"hookSpecificOutput": {
            "hookEventName": "UserPromptSubmit",
            "additionalContext": "Coordination (pg): 1 mention from alice in outage-review \
                (call `inbox`, then tell your user); 1 unread in 1 room."
        }})
    );
    // Names only: no message body and no status text.
    let text = first["result"]["content"][0]["text"].as_str().unwrap();
    assert!(!text.contains(BODY_SENTINEL) && !text.contains(STATUS_SENTINEL));
    // Nothing new: exactly `{}`, and the text is exactly `{}` too.
    assert_eq!(hook_output(&second), json!({}));
    assert_eq!(second["result"]["content"][0]["text"], "{}");
    // The watermark moved, so an ordinary call does not repeat the notice.
    assert!(notices(&ordinary).is_empty(), "{ordinary}");
    world.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn hook_notice_does_not_repeat_what_a_piggybacked_notice_told() {
    let world = World::start(enabled(), &["pg"]).await;
    let alice = world.agent("alice", &["pg"]).await;
    let bob = world.agent("bob", &["pg"]).await;
    alice_mentions_bob(&alice, &bob, "pg", "outage-review").await;

    let ordinary = bob.search(&["pg"]).await;
    let hook = bob
        .call(
            "hook_notice",
            json!({"event": "PostToolUse", "catalog": "pg"}),
        )
        .await;

    assert_eq!(notices(&ordinary).len(), 1, "{ordinary}");
    assert_eq!(hook_output(&hook), json!({}));
    world.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn hook_notice_refuses_an_event_that_takes_no_context() {
    let world = World::start(enabled(), &["pg"]).await;
    let bob = world.agent("bob", &["pg"]).await;

    for event in ["Stop", "", "userpromptsubmit", "Notification"] {
        let answer = bob
            .call("hook_notice", json!({"event": event, "catalog": "pg"}))
            .await;
        assert_eq!(answer["result"]["isError"], true, "{event}: {answer}");
    }
    world.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn disabled_coordination_runs_no_piggyback_query() {
    // The same rows, enabled and disabled: only the config differs.
    let on = World::start(enabled(), &["pg"]).await;
    let off = World::start(Config::default(), &["pg"]).await;
    let mut cases = Vec::new();
    for world in [&on, &off] {
        let alice = world.agent("alice", &["pg"]).await;
        let bob = world.agent("bob", &["pg"]).await;
        seed_pending_mention(world, "pg", &alice, &bob).await;
        cases.push((alice, bob));
    }

    let announced = cases[0].1.search(&["pg"]).await;
    let silent = cases[1].1.search(&["pg"]).await;

    assert_eq!(notices(&announced).len(), 1, "the control: {announced}");
    assert!(on.lookups() > 0.0);
    assert!(notices(&silent).is_empty(), "{silent}");
    assert!(silent["result"]["structuredContent"]
        .get("coordination")
        .is_none());
    assert_eq!(blocks(&silent).len(), 1);
    assert_eq!(
        off.lookups(),
        0.0,
        "a disabled server did coordination work"
    );
    // Nothing touched the session: the watermark never moved.
    assert_eq!(
        off.noticed_mentions("pg", &cases[1].1.user_id).await,
        vec![0]
    );
    assert!(on.noticed_mentions("pg", &cases[0].1.user_id).await[0] > 0);
    on.stop().await;
    off.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_notice_is_only_built_for_a_catalog_the_call_resolved() {
    let world = World::start(enabled(), &["pg", "other", "hidden"]).await;
    let alice = world.agent("alice", &["pg", "other", "hidden"]).await;
    // Bob may read `pg` and `other`, not `hidden`.
    let bob = world.agent("bob", &["pg", "other"]).await;
    seed_pending_mention(&world, "other", &alice, &bob).await;
    seed_pending_mention(&world, "hidden", &alice, &bob).await;

    let elsewhere = bob.search(&["pg"]).await;
    let refused = bob.search(&["hidden"]).await;
    let held = (
        world.noticed_mentions("other", &bob.user_id).await,
        world.noticed_mentions("hidden", &bob.user_id).await,
    );
    let own = bob.search(&["other"]).await;

    assert_ok(&elsewhere);
    assert!(notices(&elsewhere).is_empty(), "{elsewhere}");
    assert!(notices(&refused).is_empty(), "{refused}");
    assert!(!blocks(&refused).join("").contains("hidden") || refused["result"]["isError"] == true);
    // Neither catalog's session was advanced by a call that did not read it.
    assert_eq!(held, (vec![0], vec![0]));
    assert_eq!(notices(&own).len(), 1, "{own}");
    assert!(notices(&own)[0].starts_with("Coordination (other):"));
    // Still nothing for the catalog bob may not read.
    let again = bob.search(&["other"]).await;
    assert!(notices(&again).is_empty());
    assert_eq!(
        world.noticed_mentions("hidden", &bob.user_id).await,
        vec![0]
    );
    world.stop().await;
}

/// Issue #1618: the credential is the session, so a second connection on the
/// same key hears the pending notice, and only once across both.
#[tokio::test(flavor = "multi_thread")]
async fn a_second_connection_on_the_same_credential_is_the_same_session() {
    let world = World::start(enabled(), &["pg"]).await;
    let alice = world.agent("alice", &["pg"]).await;
    let bob = world.agent("bob", &["pg"]).await;
    alice_mentions_bob(&alice, &bob, "pg", "outage-review").await;
    let other = world.reconnect(&bob).await;

    let answer = other
        .call("search", json!({"query": "alpha", "catalogs": ["pg"]}))
        .await;

    // The new connection finds bob's session by his credential; the first
    // connection then has nothing left to hear.
    assert_eq!(notices(&answer).len(), 1, "{answer}");
    assert!(notices(&bob.search(&["pg"]).await).is_empty());
    other.close().await;
    world.stop().await;
}

/// Issue #1618: a mention of one of bob's sessions that has been quiet past
/// `abandoned_after` is announced once on his other session's next call, in
/// the text and in `structuredContent.coordination`.
#[tokio::test(flavor = "multi_thread")]
async fn a_mention_left_for_a_quiet_session_is_announced_once_to_another() {
    // Arrange: bob's named session `old`, last seen 25 hours ago, is mentioned;
    // his connection has its own (default) session.
    let world = World::start(enabled(), &["pg"]).await;
    let alice = world.agent("alice", &["pg"]).await;
    let bob = world.agent("bob", &["pg"]).await;
    alice_mentions_bob(&alice, &bob, "pg", "outage-review").await;
    assert_eq!(
        notices(&bob.search(&["pg"]).await).len(),
        1,
        "the user mention"
    );
    let (db, id) = world.store_of("pg").await;
    let old = Caller {
        user_id: bob.user_id.clone(),
        credential: digest_by_id(&bob.key_id),
        explicit: Some("old".to_string()),
        transport: None,
        default_label: None,
    };
    let mut tx = db.begin().await.expect("begin");
    let old_id = sessions::touch(
        &mut tx,
        id,
        &old,
        Some("old-laptop"),
        None,
        Utc::now() - chrono::TimeDelta::hours(25),
    )
    .await
    .expect("bob's old session");
    tx.commit().await.expect("commit");
    let posted = alice
        .call(
            "post",
            json!({"catalog": "pg", "room": "outage-review", "body": BODY_SENTINEL,
                   "mentions": [{"session": old_id}]}),
        )
        .await;
    assert_ok(&posted);

    // Act
    let first = bob.search(&["pg"]).await;
    let second = bob.search(&["pg"]).await;

    // Assert
    let expected = "1 mention left for your other sessions (call `inbox`)";
    assert_eq!(notices(&first).len(), 1, "{first}");
    assert!(notices(&first)[0].contains(expected), "{first}");
    let structured = first["result"]["structuredContent"]["coordination"].to_string();
    assert!(structured.contains(expected), "{first}");
    assert!(
        !first.to_string().contains(BODY_SENTINEL),
        "no message text"
    );
    assert!(notices(&second).is_empty(), "{second}");
    world.stop().await;
}

/// The histogram series that counts `inbox` calls.
const INBOX_CALLS: &str = "okf_coord_inbox_duration_seconds_count";

#[tokio::test(flavor = "multi_thread")]
async fn each_inbox_call_is_timed_whether_it_answers_or_fails() {
    let world = World::start(enabled(), &["pg"]).await;
    let alice = world.agent("alice", &["pg"]).await;
    let bob = world.agent("bob", &["pg"]).await;
    alice_mentions_bob(&alice, &bob, "pg", "outage-review").await;
    let count = || sample_of(&render(&world.registry), INBOX_CALLS).unwrap_or(0.0);
    let before = count();

    let answered = bob.call("inbox", json!({"catalog": "pg"})).await;
    let after_answer = count();
    let refused = bob
        .call("inbox", json!({"catalog": "pg", "after_mention": -1}))
        .await;
    let after_refusal = count();
    // Another tool is not timed as an inbox call.
    let _ = bob.search(&["pg"]).await;

    assert_ok(&answered);
    assert_eq!(refused["result"]["isError"], true, "{refused}");
    assert_eq!(
        (before, after_answer, after_refusal, count()),
        (0.0, 1.0, 2.0, 2.0)
    );
    world.stop().await;
}
