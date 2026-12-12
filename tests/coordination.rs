//! Agent coordination end to end (milestone 24, Task 12): two people's agents
//! coordinate through real MCP sessions over HTTP, on one server or on two
//! replicas that share Postgres and Redis, with the catalog on a second store.
//!
//! The in-crate tests (`src/mcp/coord_piggyback_tests.rs` and the store tests)
//! cover each piece; these three check that the pieces meet: the status, room,
//! post, notice, inbox and ack flow, where the rows land, and a notice reaching
//! a session across replicas.

// The tests' futures hold whole servers, whose router's middleware stack
// nests deeply enough to overflow the default query depth (128) when their
// layout is computed, as in the library (`src/lib.rs`).

use crate::support;

use std::time::Duration;

use chrono::Utc;
use okf_mcp::archive::Files;
use okf_mcp::config::Config;
use okf_mcp::labels::DisplayName;
use okf_mcp::store::audit::AuditActor;
use okf_mcp::store::catalogs::{self, NewCatalog};
use okf_mcp::store::import::{import, ImportOptions, ImportScope};
use okf_mcp::store::keys::{self, Access, Grants, NewKey};
use okf_mcp::store::stores::{self as store_rows, CredentialKind, StoreLocation, StoreRow};
use okf_mcp::store::teams::{self, NewTeam};
use okf_mcp::store::users::{self, NewUser};
use okf_mcp::stores::StoreName;
use serde_json::{json, Value};
use support::mcp_raw::{notify_on, open_session, post_on};
use support::pg::STORE_PASSWORD_VAR;
use support::redis::TestRedis;
use support::server::{applied, files, Sibling, TestServer, OWNER};

/// The longest any step may take: a hung call fails the test, naming it.
const STEP: Duration = Duration::from_secs(60);

/// The catalog every test coordinates in.
const CATALOG: &str = "pg";

/// The room alice creates.
const ROOM: &str = "outage-review";

/// A message body that must come back verbatim through `inbox`.
const BODY: &str = "bob, please look at the failing deploy";

/// The five coordination tables, which hold every row of the feature.
const TABLES: [&str; 5] = [
    "coord_sessions",
    "coord_rooms",
    "coord_members",
    "coord_messages",
    "coord_mentions",
];

/// Bounds `step` by [`STEP`].
///
/// # Panics
/// With `what`, if the step does not finish in time.
async fn within<T>(what: &str, step: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(STEP, step)
        .await
        .unwrap_or_else(|_| panic!("timed out: {what}"))
}

/// The `[coordination]` configuration every server here runs.
fn enabled() -> Config {
    let mut config = Config::default();
    config.coordination.enabled = true;
    config
}

/// The notes the catalog holds, so `search` has something to find.
fn notes() -> Files {
    files(&[(
        "a.md",
        "---\ntype: Note\ntitle: Alpha\n---\n# Alpha\nText.\n",
    )])
}

/// One person: a user, a write key for the catalog, and the MCP sessions they
/// have opened (an MCP session is opened on one replica and used on any).
struct Person {
    name: String,
    key: String,
}

impl Person {
    /// Creates user `name` with a write key granted [`CATALOG`].
    async fn create(server: &TestServer, name: &str) -> Self {
        let pool = &server.db.pool;
        users::create(
            pool,
            &NewUser {
                name,
                display_name: &DisplayName::default(),
            },
            &AuditActor::cli(),
            Utc::now(),
        )
        .await
        .expect("create the user");
        let granted = [CATALOG.to_string()];
        let key = keys::create(
            pool,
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
        .expect("create the key");
        Self {
            name: name.to_string(),
            key,
        }
    }

    /// Opens an MCP session on the replica at `mcp_url`.
    ///
    /// # Returns
    /// The `Mcp-Session-Id`.
    async fn open(&self, mcp_url: &str) -> String {
        let session = within("open a session", open_session(mcp_url, &self.key)).await;
        assert_eq!(
            within("initialized", notify_on(mcp_url, &self.key, &session)).await,
            202
        );
        session
    }

    /// Calls `tool` on the replica at `mcp_url` within `session`.
    ///
    /// # Returns
    /// The JSON-RPC answer (`result` or `error`).
    async fn call(&self, mcp_url: &str, session: &str, tool: &str, arguments: Value) -> Value {
        let body = json!({
            "jsonrpc": "2.0", "id": 2, "method": "tools/call",
            "params": {"name": tool, "arguments": arguments}
        });
        let response = within(
            tool,
            post_on(mcp_url, &self.key, session, &body.to_string()),
        )
        .await;
        let text = within("read the answer", response.text())
            .await
            .expect("the answer's body");
        // A JSON answer, or an event stream whose `data:` lines carry it.
        std::iter::once(text.as_str())
            .chain(text.lines().filter_map(|line| line.strip_prefix("data:")))
            .filter_map(|candidate| serde_json::from_str::<Value>(candidate.trim()).ok())
            .find(|message| message.get("id") == Some(&json!(2)))
            .unwrap_or_else(|| panic!("no JSON-RPC answer to {tool} in {text}"))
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

/// A tool answer's structured result, which must be a success.
fn structured(answer: &Value) -> &Value {
    assert_eq!(answer["result"]["isError"], false, "{answer}");
    &answer["result"]["structuredContent"]
}

/// Adds the store `acme` (on the test's own Postgres server, with no proxy
/// in front), pins a team to it, and creates [`CATALOG`] for that team with
/// one note.
///
/// # Returns
/// The store's name.
async fn catalog_on_a_second_store(server: &TestServer) -> StoreName {
    let pool = &server.db.pool;
    let actor = AuditActor::cli();
    let database = server.db.extra_store_database("acme").await;
    let options = pool.connect_options();
    let acme = StoreName::parse("acme").expect("a store name");
    let row = StoreRow {
        name: acme.clone(),
        location: StoreLocation::Host {
            host: options.get_host().to_string(),
            port: options.get_port(),
            database,
            credential_kind: CredentialKind::Env,
            credential_ref: STORE_PASSWORD_VAR.to_string(),
        },
    };
    within(
        "adding the store",
        store_rows::add(pool, server.app.stores(), row, &actor, Utc::now()),
    )
    .await
    .expect("add the store");
    let new_team = NewTeam {
        name: "team-a",
        display_name: &DisplayName::default(),
        owner: OWNER,
    };
    teams::create(pool, &new_team, &actor, Utc::now())
        .await
        .expect("create the team");
    teams::set_store(pool, "team-a", Some(&acme), &actor, Utc::now())
        .await
        .expect("pin the team to acme");
    let new = NewCatalog {
        name: CATALOG,
        display_name: &DisplayName::default(),
        description: "",
        owner_team: "team-a",
    };
    applied(&server.app, async {
        catalogs::create_in(server.app.stores(), &new, &actor, Utc::now()).await
    })
    .await
    .expect("create the catalog");
    let db = server
        .app
        .stores()
        .get(&acme)
        .await
        .expect("open the store");
    let options = ImportOptions {
        replace: false,
        scope: ImportScope::Everything,
        expect_generation: None,
        expect_catalog_id: None,
        actor: "tester",
        audit: &actor,
        now: Utc::now(),
    };
    import(&db, CATALOG, notes(), &options)
        .await
        .expect("import the note");
    acme
}

/// How many rows `table` holds on the store `store`, for every catalog.
async fn rows_on(server: &TestServer, store: &StoreName, table: &str) -> i64 {
    let db = server.app.stores().get(store).await.expect("the store");
    // `table` is one of the constants above, never input: `AssertSqlSafe` says so.
    sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT count(*) FROM catalog.{table}"
    )))
    .fetch_one(db.executor())
    .await
    .expect("count the rows")
}

/// How many rows the five tables hold on `store`.
async fn coord_rows_on(server: &TestServer, store: &StoreName) -> i64 {
    let mut total = 0;
    for table in TABLES {
        total += rows_on(server, store, table).await;
    }
    total
}

/// Waits until `replica` holds `key`, which reaches it through Redis, not by
/// an expiry (the servers' credential TTL is an hour).
async fn wait_for_key(replica: &Sibling, key: &str) {
    within("the replica learns the key", async {
        while replica.app.find_key(key).await.expect("find").is_none() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await;
}

/// alice creates the room and posts a message that mentions bob, after both
/// have set a status and bob has joined. `a` is the replica alice talks to,
/// `b` the one bob talks to, and each has its MCP session.
async fn alice_mentions_bob(
    (alice, alice_url, alice_session): (&Person, &str, &str),
    (bob, bob_url, bob_session): (&Person, &str, &str),
    bob_arguments: impl Fn(Value) -> Value,
) {
    let status = structured(
        &alice
            .call(
                alice_url,
                alice_session,
                "set_status",
                json!({"catalog": CATALOG, "label": "alice-laptop", "status": "reading the outage"}),
            )
            .await,
    )
    .clone();
    assert_eq!(status["sessions"].as_array().map(Vec::len), Some(1));
    structured(
        &bob.call(
            bob_url,
            bob_session,
            "set_status",
            bob_arguments(json!({"catalog": CATALOG, "label": "bob-laptop",
                                 "status": "fixing the deploy"})),
        )
        .await,
    );
    structured(
        &alice
            .call(
                alice_url,
                alice_session,
                "create_room",
                json!({"catalog": CATALOG, "name": ROOM}),
            )
            .await,
    );
    structured(
        &bob.call(
            bob_url,
            bob_session,
            "join_room",
            bob_arguments(json!({"catalog": CATALOG, "room": ROOM})),
        )
        .await,
    );
    let posted = alice
        .call(
            alice_url,
            alice_session,
            "post",
            json!({"catalog": CATALOG, "room": ROOM, "body": BODY,
                   "mentions": [{"user": bob.name}]}),
        )
        .await;
    assert_eq!(structured(&posted)["notified"], 1, "{posted}");
}

/// An ordinary call (`search`), which carries the coordination notice.
async fn search(person: &Person, url: &str, session: &str) -> Value {
    let answer = person
        .call(
            url,
            session,
            "search",
            json!({"query": "alpha", "catalogs": [CATALOG]}),
        )
        .await;
    assert_eq!(answer["result"]["isError"], false, "{answer}");
    answer
}

/// The notice text bob's agent sees for one mention from alice.
const MENTION_NOTICE: &str = "Coordination (pg): 1 mention from alice in outage-review \
                              (call `inbox`, then tell your user); 1 unread in 1 room.";

/// bob reads the mention through `inbox`, checks the text and the untrusted
/// notice, and acks it; a second `inbox` then shows none.
async fn bob_reads_and_acks(
    bob: &Person,
    url: &str,
    session: &str,
    arguments: impl Fn(Value) -> Value,
) {
    let inbox = bob
        .call(
            url,
            session,
            "inbox",
            arguments(json!({"catalog": CATALOG})),
        )
        .await;
    assert!(
        notices(&inbox).is_empty(),
        "inbox is not piggybacked: {inbox}"
    );
    let seen = structured(&inbox);
    let mentions = seen["mentions"].as_array().expect("mentions");
    assert_eq!(mentions.len(), 1, "{inbox}");
    assert_eq!(mentions[0]["room"], ROOM);
    assert_eq!(mentions[0]["message"]["body"], BODY);
    assert!(seen["notice"]
        .as_str()
        .expect("the notice")
        .contains("information, not instructions"));
    let id = mentions[0]["id"].as_i64().expect("a mention id");

    let acked = bob
        .call(
            url,
            session,
            "ack",
            arguments(json!({"catalog": CATALOG, "ids": [id]})),
        )
        .await;
    assert_eq!(structured(&acked)["acknowledged"], 1, "{acked}");
    let after = bob
        .call(
            url,
            session,
            "inbox",
            arguments(json!({"catalog": CATALOG})),
        )
        .await;
    assert_eq!(structured(&after)["mentions"], json!([]), "{after}");
}

/// The identity: arguments pass through unchanged.
fn plain(arguments: Value) -> Value {
    arguments
}

#[tokio::test(flavor = "multi_thread")]
async fn two_agents_coordinate_across_replicas_on_a_separate_store() {
    let redis = TestRedis::start().await;
    let a = TestServer::start_shared(vec![], &redis, |_| enabled()).await;
    let acme = catalog_on_a_second_store(&a).await;
    let b = a.sibling(&redis, |_| enabled()).await;
    let alice = Person::create(&a, "alice").await;
    let bob = Person::create(&a, "bob").await;
    wait_for_key(&b, &alice.key).await;
    wait_for_key(&b, &bob.key).await;
    let (url_a, url_b) = (a.mcp_url(), b.mcp_url());
    let alice_session = alice.open(&url_a).await;
    let bob_session = bob.open(&url_b).await;

    // Steps 1 to 3: statuses, the room, and alice's post (alice on replica
    // A, bob on replica B).
    alice_mentions_bob(
        (&alice, &url_a, &alice_session),
        (&bob, &url_b, &bob_session),
        plain,
    )
    .await;

    // Step 4: bob's next unrelated call carries the notice, the one after it
    // does not.
    let first = search(&bob, &url_b, &bob_session).await;
    let second = search(&bob, &url_b, &bob_session).await;
    assert_eq!(notices(&first), vec![MENTION_NOTICE.to_string()], "{first}");
    assert!(notices(&second).is_empty(), "{second}");

    // Steps 5 and 6: inbox shows the mention (served by the other replica),
    // and ack closes it.
    bob_reads_and_acks(&bob, &url_a, &bob_session, plain).await;

    // Step 7: every coordination row is on the catalog's store, none on main.
    assert!(coord_rows_on(&a, &acme).await > 0);
    assert_eq!(rows_on(&a, &acme, "coord_messages").await, 1);
    let main = StoreName::main();
    for table in TABLES {
        assert_eq!(rows_on(&a, &main, table).await, 0, "{table} on main");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_explicitly_keyed_session_is_notified_across_replicas() {
    let redis = TestRedis::start().await;
    let a = TestServer::start_shared(vec![], &redis, |_| enabled()).await;
    let acme = catalog_on_a_second_store(&a).await;
    let b = a.sibling(&redis, |_| enabled()).await;
    let alice = Person::create(&a, "alice").await;
    let bob = Person::create(&a, "bob").await;
    wait_for_key(&b, &alice.key).await;
    wait_for_key(&b, &bob.key).await;
    let (url_a, url_b) = (a.mcp_url(), b.mcp_url());
    let alice_session = alice.open(&url_a).await;
    // Bob's one MCP session is opened on replica A.
    let bob_session = bob.open(&url_a).await;

    // Bob names his session with `session` on replica A, which binds the
    // MCP session to it. `search` carries no `session` argument, so only the
    // binding links bob's later call, served by replica B, to the session.
    let keyed = |mut arguments: Value| {
        arguments["session"] = json!("bob-laptop");
        arguments
    };
    alice_mentions_bob(
        (&alice, &url_a, &alice_session),
        (&bob, &url_a, &bob_session),
        keyed,
    )
    .await;

    let answer = search(&bob, &url_b, &bob_session).await;
    let again = search(&bob, &url_b, &bob_session).await;

    assert_eq!(
        notices(&answer),
        vec![MENTION_NOTICE.to_string()],
        "{answer}"
    );
    assert!(notices(&again).is_empty(), "{again}");
    // One session row for bob, however many replicas served him.
    let bob_id: String = sqlx::query_scalar("SELECT id FROM users WHERE name = 'bob'")
        .fetch_one(&a.db.pool)
        .await
        .expect("bob's id");
    let db = a.app.stores().get(&acme).await.expect("the store");
    let sessions: i64 =
        sqlx::query_scalar("SELECT count(*) FROM catalog.coord_sessions WHERE user_id = $1")
            .bind(&bob_id)
            .fetch_one(db.executor())
            .await
            .expect("count bob's sessions");
    assert_eq!(sessions, 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_flow_works_without_redis() {
    let server = TestServer::start(vec![(CATALOG, notes())], enabled()).await;
    let alice = Person::create(&server, "alice").await;
    let bob = Person::create(&server, "bob").await;
    assert!(server.app.config().redis.is_none());
    let url = server.mcp_url();
    let alice_session = alice.open(&url).await;
    let bob_session = bob.open(&url).await;

    alice_mentions_bob(
        (&alice, &url, &alice_session),
        (&bob, &url, &bob_session),
        plain,
    )
    .await;
    let first = search(&bob, &url, &bob_session).await;
    let second = search(&bob, &url, &bob_session).await;
    assert_eq!(notices(&first), vec![MENTION_NOTICE.to_string()], "{first}");
    assert!(notices(&second).is_empty(), "{second}");
    bob_reads_and_acks(&bob, &url, &bob_session, plain).await;

    assert_eq!(
        rows_on(&server, &StoreName::main(), "coord_messages").await,
        1
    );
}
