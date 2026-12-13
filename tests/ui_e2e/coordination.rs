//! The Coordination page (issue #1634): presence, rooms, a room's
//! transcript and the signed-in user's mentions, read only; agent text shown
//! as literal text; polling that stops when the page is left; and the page's
//! "coordination is off" answer.

use chrono::Utc;
use okf_mcp::config::Config;
use okf_mcp::coord::session::Caller;
use okf_mcp::store::audit::AuditActor;
use okf_mcp::store::coord::messages::{self, MentionTarget, NewMessage};
use okf_mcp::store::coord::rooms::{self, NewRoom};
use okf_mcp::store::coord::sessions;
use okf_mcp::store::keys::Access;
use okf_mcp::store::users::{self, NewUser};
use okf_mcp::stores::CatalogDb;
use serde_json::json;
use sqlx::PgPool;

use crate::support::server::{files, TestServer, OWNER};
use crate::support::stores::main_store;
use crate::ui_e2e::harness::{drive, Ui};

/// What a hostile agent writes: markup and script.
const HOSTILE: &str =
    "<img src=x onerror=\"window.__pwned = 1\"><script>window.__pwned = 1</script><b>bold</b>";

/// The seeded catalog: its id and store, the owner's id and a second user's.
struct Seed {
    catalog: i64,
    store: CatalogDb,
    owner: String,
    bob: String,
}

/// A server with `main`, coordination as given, and a read key on it.
async fn server(enabled: bool) -> (TestServer, String) {
    let mut config = Config::default();
    config.coordination.enabled = enabled;
    let server =
        TestServer::start(vec![("main", files(&[("index.md", "# Main\n")]))], config).await;
    let key = server
        .key("coord-reader", Access::Read, &["main"], Some("main"))
        .await;
    (server, key)
}

/// Creates user `bob` and finds the owner and the catalog.
async fn seed(pool: &PgPool) -> Seed {
    let bob = users::create(
        pool,
        &NewUser {
            name: "bob",
            display_name: &okf_mcp::labels::DisplayName::default(),
        },
        &AuditActor::cli(),
        Utc::now(),
    )
    .await
    .expect("create bob")
    .id;
    let owner: String = sqlx::query_scalar("SELECT id FROM users WHERE name = $1")
        .bind(OWNER)
        .fetch_one(pool)
        .await
        .expect("find the owner");
    let catalog: i64 = sqlx::query_scalar("SELECT id FROM catalogs WHERE name = 'main'")
        .fetch_one(pool)
        .await
        .expect("find `main`");
    Seed {
        catalog,
        store: main_store(pool),
        owner,
        bob,
    }
}

impl Seed {
    /// A session of `user` keyed `key`, seen now.
    async fn session(&self, user: &str, key: &str, label: &str, status: &str) -> i64 {
        let who = Caller {
            user_id: user.to_string(),
            credential: format!("credential-of-{user}"),
            explicit: Some(key.to_string()),
            transport: None,
            default_label: None,
        };
        let mut tx = self.store.begin().await.expect("begin");
        let id = sessions::touch(
            &mut tx,
            self.catalog,
            &who,
            Some(label),
            Some(status),
            Utc::now(),
        )
        .await
        .expect("touch");
        tx.commit().await.expect("commit");
        id
    }

    /// A live room made by bob, with the owner as a member.
    async fn room(&self, name: &str, topic: &str, concept: Option<&str>) -> i64 {
        let new = NewRoom {
            name,
            topic,
            concept_path: concept,
            created_by: &self.bob,
        };
        let id = rooms::create(&self.store, self.catalog, &new, 100, Utc::now())
            .await
            .expect("create the room");
        rooms::join(&self.store, self.catalog, id, &self.owner, Utc::now())
            .await
            .expect("join");
        id
    }

    /// Posts `body` as bob's session, mentioning the owner when asked.
    async fn post(&self, room: i64, session: i64, body: &str, mention_owner: bool) {
        let targets = [MentionTarget {
            user_id: self.owner.clone(),
            session_id: None,
        }];
        let new = NewMessage {
            room_id: room,
            author_user_id: &self.bob,
            author_session_id: session,
            body,
            mentions: if mention_owner { &targets } else { &[] },
        };
        messages::insert(&self.store, self.catalog, &new, Utc::now())
            .await
            .expect("post")
            .expect("a member of a live room");
    }

    /// Every coordination row as JSON text, to compare before and after.
    async fn dump(&self) -> Vec<String> {
        let mut all = Vec::new();
        for statement in [
            "SELECT to_jsonb(t)::text FROM coord_sessions t ORDER BY 1",
            "SELECT to_jsonb(t)::text FROM coord_members t ORDER BY 1",
            "SELECT to_jsonb(t)::text FROM coord_mentions t ORDER BY 1",
        ] {
            let rows: Vec<String> = sqlx::query_scalar(statement)
                .fetch_all(self.store.executor())
                .await
                .expect("dump");
            all.extend(rows);
        }
        all
    }
}

/// The Coordination page's text at `selector`, trimmed.
fn shown(ui: &Ui, selector: &str) -> String {
    ui.text(selector).trim().to_string()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_page_shows_presence_rooms_mentions_and_a_transcript_that_follows_new_messages() {
    let (server, key) = server(true).await;
    let seed = seed(&server.db.pool).await;
    let bob_session = seed
        .session(&seed.bob, "bot", "bob-bot", "deploying the fix")
        .await;
    let outage = seed
        .room("outage-review", "Tuesday outage", Some("/infra/backups.md"))
        .await;
    seed.post(outage, bob_session, "hello all", false).await;
    seed.post(outage, bob_session, "please look at this", true)
        .await;
    let before = seed.dump().await;
    let seed = std::sync::Arc::new(seed);
    let later = std::sync::Arc::clone(&seed);
    let handle = tokio::runtime::Handle::current();
    drive(server.base.clone(), move |ui| {
        ui.login(&key);
        ui.eval(
            "async () => { (await import('/ui/js/pages/coordination.js')).setCoordinationPoll(300); }",
            json!(null),
        );
        ui.click("a[data-nav=coordination]");
        ui.wait_text("#coord-sessions", "bob-bot");
        assert!(shown(ui, "#coord-sessions").contains("deploying the fix"));
        assert!(shown(ui, "#coord-sessions").contains("active"));
        ui.wait_text("#coord-rooms", "outage-review");
        assert!(shown(ui, "#coord-rooms").contains("Tuesday outage"));
        assert!(shown(ui, "#coord-rooms").contains("/infra/backups.md"));
        ui.wait_text("#coord-mentions", "please look at this");
        // The concept link goes to the console's Browse page.
        let href = ui.attribute("#coord-rooms a", "href");
        assert!(href.contains("#/browse/main/infra/backups.md"), "{href}");

        // Opening the room shows its transcript with the author's label.
        ui.eval(
            "() => [...document.querySelectorAll('#coord-rooms tbody tr')] \
               .find(tr => tr.textContent.includes('outage-review')).click()",
            json!(null),
        );
        ui.wait_text("#coord-messages", "hello all");
        assert!(shown(ui, "#coord-messages").contains("bob-bot"));
        assert!(!shown(ui, "#coord-messages").contains("later news"));
        // A message posted now shows up without any click.
        handle.block_on(later.post(outage, bob_session, "later news", false));
        ui.wait_text("#coord-messages", "later news");
        let count = ui.eval(
            "() => document.querySelectorAll('#coord-messages .coord-message').length",
            json!(null),
        );
        assert_eq!(count, json!(3));

        // Leaving the page stops its polling: no request after it is left.
        ui.eval(
            "() => { window.__coord = 0; const real = window.fetch; \
               window.fetch = (...args) => { if (String(args[0]).includes('/coordination')) window.__coord++; \
               return real(...args); }; }",
            json!(null),
        );
        ui.open("/recent");
        ui.wait_visible("#recent-scope");
        let at_leave = ui.eval("() => window.__coord", json!(null));
        std::thread::sleep(std::time::Duration::from_millis(1500));
        assert_eq!(ui.eval("() => window.__coord", json!(null)), at_leave);
    })
    .await;
    // Looking made nobody present, moved no read position and acknowledged nothing.
    assert_eq!(seed.dump().await, before);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn agent_text_is_shown_as_literal_text_never_as_markup() {
    let (server, key) = server(true).await;
    let seed = seed(&server.db.pool).await;
    let session = seed.session(&seed.bob, "bot", HOSTILE, HOSTILE).await;
    let room = seed.room("hostile-room", HOSTILE, None).await;
    seed.post(room, session, HOSTILE, true).await;
    drive(server.base.clone(), move |ui| {
        ui.login(&key);
        ui.click("a[data-nav=coordination]");
        ui.wait_text("#coord-mentions", "window.__pwned");
        // Every place the text appears holds it literally.
        for selector in ["#coord-sessions", "#coord-rooms", "#coord-mentions"] {
            assert!(shown(ui, selector).contains("<b>bold</b>"), "{selector}");
        }
        ui.open("/coordination/hostile-room");
        ui.wait_text("#coord-messages", "<script>");
        assert!(shown(ui, "#coord-messages").contains("<img src=x"));
        // No element was made from it, and no script ran.
        let made = ui.eval(
            "() => document.querySelectorAll('#main img, #main script, #main b').length",
            json!(null),
        );
        assert_eq!(made, json!(0));
        assert_eq!(
            ui.eval("() => window.__pwned ?? null", json!(null)),
            json!(null)
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_page_says_coordination_is_off() {
    let (server, key) = server(false).await;
    drive(server.base.clone(), move |ui| {
        ui.login(&key);
        ui.click("a[data-nav=coordination]");
        ui.wait_visible("#coord-off");
        assert!(shown(ui, "#coord-off").contains("Coordination is off"));
        assert!(!ui.page.is_visible("#coord-overview").expect("visible"));
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_reused_room_name_never_joins_two_transcripts() {
    let (server, key) = server(true).await;
    let seed = seed(&server.db.pool).await;
    let session = seed.session(&seed.bob, "bot", "bob-bot", "").await;
    let old = seed.room("outage-review", "first", None).await;
    seed.post(old, session, "old room message", false).await;
    let seed = std::sync::Arc::new(seed);
    let later = std::sync::Arc::clone(&seed);
    let handle = tokio::runtime::Handle::current();
    drive(server.base.clone(), move |ui| {
        ui.login(&key);
        ui.eval(
            "async () => { (await import('/ui/js/pages/coordination.js')).setCoordinationPoll(300); }",
            json!(null),
        );
        ui.open("/coordination/outage-review");
        ui.wait_text("#coord-messages", "old room message");
        // Archive the room and make another with its name, with a message.
        handle.block_on(async {
            assert!(rooms::archive(&later.store, later.catalog, old, Utc::now())
                .await
                .expect("archive"));
            let again = later.room("outage-review", "second", None).await;
            later.post(again, session, "new room message", false).await;
        });
        ui.wait_text("#coord-messages", "new room message");
        ui.wait_visible("#coord-replaced");
        // Only the new room's transcript is drawn.
        let shown = shown(ui, "#coord-messages");
        assert!(!shown.contains("old room message"), "{shown}");
        let count = ui.eval(
            "() => document.querySelectorAll('#coord-messages .coord-message').length",
            json!(null),
        );
        assert_eq!(count, json!(1));
    })
    .await;
}
