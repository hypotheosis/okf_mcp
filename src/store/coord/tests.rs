//! Tests of the coordination store layer (plan Task 3). They run in both
//! `OKF_TEST_STORE` modes: the catalog's rows are in the account database in
//! one and in a second database in the other.

use std::future::Future;
use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use sqlx::PgPool;

use super::mentions::{self, OpenMention};
use super::messages::{self, MentionTarget, NewMessage, PageRequest, Viewer};
use super::rooms::{self, NewRoom};
use super::sessions;
use crate::coord::session::Caller;
use crate::db::{store_pool, test_db};
use crate::store::coord_migration_tests::{catalog, now};
use crate::stores::CatalogDb;

/// The longest any wait in these tests may take.
const LIMIT: Duration = Duration::from_secs(30);

/// Fails the test, naming `what`, if `future` takes longer than [`LIMIT`].
async fn bounded<T>(what: &str, future: impl Future<Output = T>) -> T {
    tokio::time::timeout(LIMIT, future)
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {what}"))
}

/// `now()` plus `minutes`.
fn at(minutes: i64) -> DateTime<Utc> {
    now() + TimeDelta::minutes(minutes)
}

/// A caller of `user`, with an explicit key and/or a connection digest.
/// The quiet rule at `at`, with the default `abandoned_after` of a day.
fn quiet(at: DateTime<Utc>) -> mentions::Quiet {
    mentions::Quiet {
        now: at,
        after: TimeDelta::hours(24),
    }
}

fn caller(user: &str, explicit: Option<&str>, transport: Option<&str>) -> Caller {
    on_credential(user, CREDENTIAL, explicit, transport)
}

/// The credential digest [`caller`] uses.
const CREDENTIAL: &str = "cred-1";

/// A caller of `user` on `credential` (a digest), as [`caller`] builds one.
fn on_credential(
    user: &str,
    credential: &str,
    explicit: Option<&str>,
    transport: Option<&str>,
) -> Caller {
    Caller {
        user_id: user.to_string(),
        credential: credential.to_string(),
        explicit: explicit.map(str::to_string),
        transport: transport.map(str::to_string),
        default_label: None,
    }
}

/// One catalog on the test store.
struct Fixture {
    db: crate::db::pg_support::TestDb,
    store: CatalogDb,
    pool: PgPool,
    id: i64,
}

async fn fixture() -> Fixture {
    let db = test_db().await;
    let id = catalog(&db.pool, "pg").await;
    Fixture {
        store: CatalogDb::main_of(&db.pool),
        pool: store_pool(&db.pool),
        db,
        id,
    }
}

impl Fixture {
    /// Another catalog on the same store.
    async fn other(&self, name: &str) -> i64 {
        catalog(&self.db.pool, name).await
    }

    /// `sessions::touch` in its own transaction.
    async fn touch(
        &self,
        who: &Caller,
        label: Option<&str>,
        status: Option<&str>,
        when: DateTime<Utc>,
    ) -> i64 {
        self.touch_in(self.id, who, label, status, when).await
    }

    async fn touch_in(
        &self,
        catalog_id: i64,
        who: &Caller,
        label: Option<&str>,
        status: Option<&str>,
        when: DateTime<Utc>,
    ) -> i64 {
        let mut tx = self.store.begin().await.unwrap();
        let id = sessions::touch(&mut tx, catalog_id, who, label, status, when)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        id
    }

    /// A session of `user` keyed `key`.
    async fn session(&self, user: &str, key: &str) -> i64 {
        self.touch(&caller(user, Some(key), None), None, None, now())
            .await
    }

    /// A live room created by `by` with no limit worth meeting.
    async fn room(&self, name: &str, by: &str) -> i64 {
        let new = NewRoom {
            name,
            topic: "",
            concept_path: None,
            created_by: by,
        };
        rooms::create(&self.store, self.id, &new, 10_000, now())
            .await
            .unwrap()
    }

    async fn join(&self, room: i64, user: &str) {
        assert!(rooms::join(&self.store, self.id, room, user, now())
            .await
            .unwrap());
    }

    /// Posts `body` as `user`'s `session`, mentioning `targets`.
    async fn post(
        &self,
        room: i64,
        user: &str,
        session: i64,
        body: &str,
        targets: &[MentionTarget],
    ) -> i64 {
        let new = NewMessage {
            room_id: room,
            author_user_id: user,
            author_session_id: session,
            body,
            mentions: targets,
        };
        messages::insert(&self.store, self.id, &new, now())
            .await
            .unwrap()
            .expect("the author is a member of a live room")
    }

    async fn open(&self, user: &str, session: i64) -> Vec<OpenMention> {
        mentions::open_for(&self.store, self.id, user, session, 0, 1000)
            .await
            .unwrap()
    }

    async fn notice(&self, user: &str, session: i64) -> mentions::PendingNotice {
        mentions::pending_notice(&self.store, self.id, session, user, quiet(now()))
            .await
            .unwrap()
    }

    async fn read_all(&self, room: i64, user: &str, session: i64) -> Vec<messages::MessageRow> {
        let request = PageRequest {
            room_id: room,
            after: 0,
            limit: 1000,
        };
        let viewer = Viewer {
            user_id: user,
            session_id: session,
        };
        messages::page(&self.store, self.id, &request, &viewer)
            .await
            .unwrap()
    }

    async fn cursor(&self, room: i64, user: &str) -> Option<i64> {
        rooms::cursor(&self.store, self.id, room, user)
            .await
            .unwrap()
    }

    async fn unread(&self, user: &str, room_name: &str) -> i64 {
        rooms::list(&self.store, self.id, user)
            .await
            .unwrap()
            .into_iter()
            .find(|room| room.name == room_name)
            .expect("the room is listed")
            .unread
    }
}

/// A mention of every session of `user`.
fn user_mention(user: &str) -> MentionTarget {
    MentionTarget {
        user_id: user.to_string(),
        session_id: None,
    }
}

/// A mention of one session of `user`.
fn session_mention(user: &str, session: i64) -> MentionTarget {
    MentionTarget {
        user_id: user.to_string(),
        session_id: Some(session),
    }
}

// ---- sessions ----

#[tokio::test(flavor = "multi_thread")]
async fn touch_creates_then_refreshes_a_session() {
    // Arrange
    let fx = fixture().await;
    let alice = caller("alice", Some("alice-key"), None);

    // Act
    let created = fx
        .touch(&alice, Some("alice-laptop"), Some("reading logs"), at(0))
        .await;
    let again = fx.touch(&alice, None, None, at(5)).await;
    let renamed = fx.touch(&alice, None, Some(""), at(6)).await;
    let bobs = fx
        .touch(&caller("bob", Some("alice-key"), None), None, None, at(0))
        .await;

    // Assert
    assert_eq!(again, created, "the same key is the same session");
    assert_eq!(renamed, created);
    assert_ne!(
        bobs, created,
        "the same key under another user is another session"
    );
    let row = sessions::by_id(&fx.store, fx.id, created)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.label, "alice-laptop", "no new label keeps the old one");
    assert_eq!(row.status, "", "an empty status clears it");
    assert_eq!(row.last_seen, at(6));
    let default = sessions::by_id(&fx.store, fx.id, bobs)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(default.label, sessions::DEFAULT_LABEL);
    assert!(sessions::has_any(&fx.store, fx.id, "alice").await.unwrap());
    assert!(!sessions::has_any(&fx.store, fx.id, "carol").await.unwrap());
    assert!(sessions::by_id(&fx.store, fx.id + 1000, created)
        .await
        .unwrap()
        .is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn touch_never_moves_last_seen_back() {
    let fx = fixture().await;
    let alice = caller("alice", Some("k"), None);
    let id = fx.touch(&alice, None, None, at(10)).await;

    fx.touch(&alice, None, None, at(3)).await;

    let row = sessions::by_id(&fx.store, fx.id, id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.last_seen, at(10));
}

#[tokio::test(flavor = "multi_thread")]
async fn active_total_counts_sessions_of_every_catalog_seen_since_the_cutoff() {
    // Arrange: two sessions seen at or after the cutoff in two catalogs, and
    // two that are older.
    let fx = fixture().await;
    let elsewhere = fx.other("other").await;
    fx.touch(&caller("alice", Some("a"), None), None, None, at(-1))
        .await;
    fx.touch_in(
        elsewhere,
        &caller("bob", Some("b"), None),
        None,
        None,
        at(0),
    )
    .await;
    fx.touch(&caller("carol", Some("c"), None), None, None, at(-3))
        .await;
    fx.touch_in(
        elsewhere,
        &caller("dave", Some("d"), None),
        None,
        None,
        at(-60),
    )
    .await;

    // Act
    let active = sessions::active_total(fx.store.executor(), at(-2))
        .await
        .unwrap();
    let none = sessions::active_total(fx.store.executor(), at(1))
        .await
        .unwrap();

    // Assert
    assert_eq!(active, 2);
    assert_eq!(none, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn live_lists_only_sessions_seen_since_the_cutoff() {
    // Arrange
    let fx = fixture().await;
    let fresh = fx
        .touch(&caller("alice", Some("a"), None), Some("one"), None, at(-1))
        .await;
    let older = fx
        .touch(&caller("bob", Some("b"), None), Some("two"), None, at(-10))
        .await;
    fx.touch(
        &caller("carol", Some("c"), None),
        Some("three"),
        None,
        at(-40),
    )
    .await;
    let elsewhere = fx.other("other").await;
    fx.touch_in(
        elsewhere,
        &caller("dave", Some("d"), None),
        None,
        None,
        at(0),
    )
    .await;
    let room = fx.room("outage-review", "bob").await;

    // Act
    let all = sessions::live(&fx.store, fx.id, at(-30), None)
        .await
        .unwrap();
    let in_room = sessions::live(&fx.store, fx.id, at(-30), Some(room))
        .await
        .unwrap();
    let foreign_room = sessions::live(&fx.store, elsewhere, at(-30), Some(room))
        .await
        .unwrap();

    // Assert
    let ids = |rows: &[sessions::SessionRow]| rows.iter().map(|row| row.id).collect::<Vec<_>>();
    assert_eq!(
        ids(&all),
        [fresh, older],
        "newest first, the stale one left out"
    );
    assert_eq!(ids(&in_room), [older], "only members of the room");
    assert!(
        foreign_room.is_empty(),
        "a room of another catalog matches nobody"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn find_resolves_explicit_then_bound_connection_then_the_credentials_default() {
    // Arrange
    let fx = fixture().await;
    let default = fx
        .touch(&caller("alice", None, Some("digest-1")), None, None, now())
        .await;
    let by_key = fx.session("alice", "alice-key").await;
    let find = |who: Caller| {
        let store = fx.store.clone();
        let id = fx.id;
        async move { sessions::find(&store, id, &who).await.unwrap() }
    };

    // Act and assert
    // No explicit key: the connection's bound row.
    assert_eq!(
        find(caller("alice", None, Some("digest-1"))).await,
        Some(default)
    );
    // An explicit key wins over the connection.
    assert_eq!(
        find(caller("alice", Some("alice-key"), Some("digest-1"))).await,
        Some(by_key)
    );
    // An explicit key that matches nothing finds nothing; it never falls back.
    assert_eq!(
        find(caller("alice", Some("nope"), Some("digest-1"))).await,
        None
    );
    // Binding the connection to the keyed session makes the connection find it.
    fx.touch(
        &caller("alice", Some("alice-key"), Some("digest-1")),
        None,
        None,
        now(),
    )
    .await;
    assert_eq!(
        find(caller("alice", None, Some("digest-1"))).await,
        Some(by_key)
    );
    // Issue #1618: with no binding, the credential's default identity, so a
    // reconnect or a stateless call keeps the same session.
    assert_eq!(find(caller("alice", None, None)).await, Some(default));
    assert_eq!(
        find(caller("alice", None, Some("digest-2"))).await,
        Some(default)
    );
    // Another credential, or another user: nothing.
    assert_eq!(
        find(on_credential("alice", "cred-2", None, Some("digest-1"))).await,
        None
    );
    assert_eq!(
        find(caller("bob", Some("alice-key"), Some("digest-1"))).await,
        None
    );
    // `find` never creates a row.
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM catalog.coord_sessions")
        .fetch_one(&fx.pool)
        .await
        .unwrap();
    assert_eq!(rows, 2);
}

/// Issue #1618: the identity is the credential's, not the connection's.
#[tokio::test(flavor = "multi_thread")]
async fn connections_on_one_credential_share_an_identity_and_credentials_do_not() {
    // Arrange
    let fx = fixture().await;

    // Act
    let first = fx
        .touch(&caller("alice", None, Some("conn-1")), None, None, at(0))
        .await;
    let reconnect = fx
        .touch(&caller("alice", None, Some("conn-2")), None, None, at(1))
        .await;
    let stateless = fx
        .touch(&caller("alice", None, None), None, None, at(2))
        .await;
    let other_credential = fx
        .touch(
            &on_credential("alice", "cred-2", None, Some("conn-3")),
            None,
            None,
            at(3),
        )
        .await;
    let worker_one = fx
        .touch(&caller("alice", Some("worker"), None), None, None, at(4))
        .await;
    let worker_two = fx
        .touch(
            &on_credential("alice", "cred-2", Some("worker"), None),
            None,
            None,
            at(5),
        )
        .await;

    // Assert
    assert_eq!(reconnect, first, "a reconnect keeps the id");
    assert_eq!(stateless, first, "a stateless call keeps the id");
    assert_ne!(other_credential, first, "another credential, another id");
    assert_ne!(worker_one, worker_two, "one name under two credentials");
    assert_ne!(worker_one, first, "a named session is its own");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_identity_takes_the_oauth_clients_name_unless_given_a_label() {
    // Arrange
    let fx = fixture().await;
    let mut named = caller("alice", None, None);
    named.default_label = Some("Claude Desktop".to_string());
    let mut labelled = on_credential("alice", "cred-2", None, None);
    labelled.default_label = Some("Claude Desktop".to_string());

    // Act
    let by_client = fx.touch(&named, None, None, now()).await;
    let by_label = fx.touch(&labelled, Some("laptop"), None, now()).await;
    let plain = fx
        .touch(
            &on_credential("alice", "cred-3", None, None),
            None,
            None,
            now(),
        )
        .await;

    // Assert
    let label = |id: i64| {
        let store = fx.store.clone();
        let catalog = fx.id;
        async move {
            sessions::by_id(&store, catalog, id)
                .await
                .unwrap()
                .unwrap()
                .label
        }
    };
    assert_eq!(label(by_client).await, "Claude Desktop");
    assert_eq!(label(by_label).await, "laptop");
    assert_eq!(label(plain).await, sessions::DEFAULT_LABEL);
}

#[tokio::test(flavor = "multi_thread")]
async fn touch_moves_the_transport_to_the_session_last_used() {
    // Arrange
    let fx = fixture().await;
    let first = fx
        .touch(
            &caller("alice", Some("one"), Some("digest-1")),
            None,
            None,
            now(),
        )
        .await;
    let second = fx
        .touch(&caller("alice", Some("two"), None), None, None, now())
        .await;
    let transport = |id: i64| {
        let pool = fx.pool.clone();
        async move {
            sqlx::query_scalar::<_, Option<String>>(
                "SELECT transport FROM catalog.coord_sessions WHERE id = $1",
            )
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap()
        }
    };
    assert_eq!(transport(first).await.as_deref(), Some("digest-1"));

    // Act: the same connection now uses the second session.
    let again = fx
        .touch(
            &caller("alice", Some("two"), Some("digest-1")),
            None,
            None,
            now(),
        )
        .await;

    // Assert
    assert_eq!(again, second);
    assert_eq!(
        transport(first).await,
        None,
        "cleared from the other session"
    );
    assert_eq!(transport(second).await.as_deref(), Some("digest-1"));
    // A call with a key and no header leaves the binding where it is.
    fx.touch(&caller("alice", Some("one"), None), None, None, now())
        .await;
    assert_eq!(transport(second).await.as_deref(), Some("digest-1"));
    // Another user may use the same digest.
    let bob = fx
        .touch(&caller("bob", None, Some("digest-1")), None, None, now())
        .await;
    assert_eq!(transport(bob).await.as_deref(), Some("digest-1"));
    assert_eq!(transport(second).await.as_deref(), Some("digest-1"));
}

#[tokio::test(flavor = "multi_thread")]
async fn two_touches_of_one_user_on_one_connection_never_collide() {
    let fx = fixture().await;
    let tasks: Vec<_> = (0..6)
        .map(|n| {
            let store = fx.store.clone();
            let id = fx.id;
            tokio::spawn(async move {
                let who = caller("alice", Some(&format!("key-{n}")), Some("digest-1"));
                let mut tx = store.begin().await.unwrap();
                let session = sessions::touch(&mut tx, id, &who, None, None, now()).await;
                tx.commit().await.unwrap();
                session
            })
        })
        .collect();

    for task in tasks {
        bounded("a touch", task)
            .await
            .unwrap()
            .expect("no unique violation");
    }

    let bound: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM catalog.coord_sessions WHERE transport = 'digest-1'",
    )
    .fetch_one(&fx.pool)
    .await
    .unwrap();
    assert_eq!(bound, 1, "one session per connection");
}

#[tokio::test(flavor = "multi_thread")]
async fn prune_deletes_old_sessions_and_their_mentions_fall_to_the_user() {
    // Arrange
    let fx = fixture().await;
    let old = fx
        .touch(&caller("bob", Some("old"), None), None, None, at(-60 * 30))
        .await;
    let live = fx
        .touch(&caller("bob", Some("live"), None), None, None, at(0))
        .await;
    let alice = fx.session("alice", "a").await;
    let room = fx.room("outage-review", "alice").await;
    fx.join(room, "bob").await;
    fx.post(
        room,
        "alice",
        alice,
        "to old",
        &[session_mention("bob", old)],
    )
    .await;
    fx.post(room, "alice", alice, "to bob", &[user_mention("bob")])
        .await;
    fx.post(
        room,
        "alice",
        alice,
        "to live",
        &[session_mention("bob", live)],
    )
    .await;

    // Act
    let mut tx = fx.store.begin().await.unwrap();
    let none = sessions::prune(&mut tx, at(-60 * 40), 10).await.unwrap();
    let pruned = sessions::prune(&mut tx, at(-60), 10).await.unwrap();
    tx.commit().await.unwrap();

    // Assert
    assert_eq!(none, 0);
    assert_eq!(pruned, 1);
    assert!(sessions::by_id(&fx.store, fx.id, old)
        .await
        .unwrap()
        .is_none());
    // Issue #1618: the deleted session's mention is now a mention of bob, so
    // his live session sees all three.
    assert_eq!(fx.open("bob", live).await.len(), 3);
    let of_the_user: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM catalog.coord_mentions WHERE target_session_id IS NULL",
    )
    .fetch_one(&fx.pool)
    .await
    .unwrap();
    assert_eq!(of_the_user, 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn prune_stops_at_its_limit() {
    let fx = fixture().await;
    for n in 0..3 {
        fx.touch(
            &caller("bob", Some(&format!("k{n}")), None),
            None,
            None,
            at(-60 * 30),
        )
        .await;
    }

    let mut tx = fx.store.begin().await.unwrap();
    let first = sessions::prune(&mut tx, at(0), 2).await.unwrap();
    let second = sessions::prune(&mut tx, at(0), 2).await.unwrap();
    tx.commit().await.unwrap();

    assert_eq!((first, second), (2, 1));
}

// ---- rooms ----

#[tokio::test(flavor = "multi_thread")]
async fn room_limit_is_enforced_per_catalog() {
    // Arrange
    let fx = fixture().await;
    let elsewhere = fx.other("other").await;
    let create = |catalog_id: i64, name: &'static str| {
        let store = fx.store.clone();
        async move {
            let new = NewRoom {
                name,
                topic: "",
                concept_path: None,
                created_by: "alice",
            };
            rooms::create(&store, catalog_id, &new, 2, now()).await
        }
    };
    let first = create(fx.id, "one").await.unwrap();
    create(fx.id, "two").await.unwrap();

    // Act
    let third = create(fx.id, "three").await.unwrap_err();
    let other_catalog = create(elsewhere, "three").await;
    let duplicate = create(elsewhere, "three").await.unwrap_err();
    assert!(rooms::archive(&fx.store, fx.id, first, now())
        .await
        .unwrap());
    let after_archive = create(fx.id, "three").await;
    let reused_name = create(fx.id, "one").await;

    // Assert
    assert_eq!(third.kind(), "LimitExceeded");
    assert!(matches!(
        third,
        crate::error::OkfError::LimitExceeded {
            limit: "coord_rooms",
            ..
        }
    ));
    assert!(other_catalog.is_ok(), "the limit is per catalog");
    assert_eq!(duplicate.kind(), "AlreadyExists");
    assert!(after_archive.is_ok(), "archiving frees a slot");
    assert_eq!(
        reused_name.unwrap_err().kind(),
        "LimitExceeded",
        "two live rooms again"
    );
    let creator_joined = fx.cursor(first, "alice").await;
    assert_eq!(creator_joined, None, "an archived room has no cursor");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_duplicate_live_name_is_refused_and_an_archived_name_can_return() {
    let fx = fixture().await;
    let first = fx.room("outage-review", "alice").await;
    let taken = rooms::create(
        &fx.store,
        fx.id,
        &NewRoom {
            name: "outage-review",
            topic: "",
            concept_path: None,
            created_by: "bob",
        },
        10,
        now(),
    )
    .await
    .unwrap_err();
    assert_eq!(taken.kind(), "AlreadyExists");

    assert!(rooms::archive(&fx.store, fx.id, first, now())
        .await
        .unwrap());
    assert!(
        !rooms::archive(&fx.store, fx.id, first, now())
            .await
            .unwrap(),
        "already archived"
    );
    let again = fx.room("outage-review", "bob").await;

    assert_ne!(again, first);
    let found = rooms::by_name(&fx.store, fx.id, "outage-review")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(found.id, again);
    assert!(rooms::by_name(&fx.store, fx.id, "missing")
        .await
        .unwrap()
        .is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn concurrent_creators_at_the_room_limit_cannot_exceed_it() {
    // Arrange: one below the limit.
    let fx = fixture().await;
    let limit = 5;
    for n in 0..limit - 1 {
        fx.room(&format!("room-{n}"), "alice").await;
    }

    // Act: several creators at once, each with its own name.
    let tasks: Vec<_> = (0..8)
        .map(|n| {
            let store = fx.store.clone();
            let id = fx.id;
            tokio::spawn(async move {
                let name = format!("racer-{n}");
                let new = NewRoom {
                    name: &name,
                    topic: "",
                    concept_path: None,
                    created_by: "bob",
                };
                rooms::create(&store, id, &new, limit, now()).await
            })
        })
        .collect();
    let mut created = 0;
    for task in tasks {
        match bounded("a room creator", task).await.unwrap() {
            Ok(_) => created += 1,
            Err(error) => assert_eq!(error.kind(), "LimitExceeded", "{error}"),
        }
    }

    // Assert
    assert_eq!(created, 1, "exactly one creator gets the last slot");
    let live: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM catalog.coord_rooms WHERE catalog_id = $1 AND archived_at IS NULL",
    )
    .bind(fx.id)
    .fetch_one(&fx.pool)
    .await
    .unwrap();
    assert_eq!(live, i64::from(limit));
}

#[tokio::test(flavor = "multi_thread")]
async fn joining_starts_the_cursor_at_the_newest_message() {
    // Arrange
    let fx = fixture().await;
    let alice = fx.session("alice", "a").await;
    let room = fx.room("outage-review", "alice").await;
    fx.post(room, "alice", alice, "one", &[]).await;
    let newest = fx.post(room, "alice", alice, "two", &[]).await;

    // Act
    fx.join(room, "bob").await;

    // Assert
    assert_eq!(fx.cursor(room, "bob").await, Some(newest));
    assert_eq!(fx.unread("bob", "outage-review").await, 0);
    // Joining again keeps a moved cursor where it is.
    let later = fx.post(room, "alice", alice, "three", &[]).await;
    assert_eq!(fx.unread("bob", "outage-review").await, 1);
    messages::advance_cursor(&fx.store, fx.id, room, "bob", later)
        .await
        .unwrap();
    fx.join(room, "bob").await;
    assert_eq!(fx.cursor(room, "bob").await, Some(later));
    // A room that is not live reports false.
    assert!(!rooms::join(&fx.store, fx.id, room + 1000, "bob", now())
        .await
        .unwrap());
    let elsewhere = fx.other("other").await;
    assert!(!rooms::join(&fx.store, elsewhere, room, "bob", now())
        .await
        .unwrap());
    // Not a member of a room never joined: no cursor, no unread.
    assert_eq!(fx.cursor(room, "carol").await, None);
    let listing = rooms::list(&fx.store, fx.id, "carol").await.unwrap();
    assert!(!listing[0].joined);
    assert_eq!(listing[0].unread, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn leaving_forgets_the_cursor_so_rejoining_does_not_resurrect_unread() {
    let fx = fixture().await;
    let alice = fx.session("alice", "a").await;
    let room = fx.room("outage-review", "alice").await;
    fx.join(room, "bob").await;
    fx.post(room, "alice", alice, "while bob was here", &[])
        .await;
    assert_eq!(fx.unread("bob", "outage-review").await, 1);

    assert!(rooms::leave(&fx.store, fx.id, room, "bob").await.unwrap());
    assert!(!rooms::leave(&fx.store, fx.id, room, "bob").await.unwrap());
    fx.post(room, "alice", alice, "while bob was away", &[])
        .await;
    fx.join(room, "bob").await;

    assert_eq!(fx.unread("bob", "outage-review").await, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn cursor_never_moves_backwards() {
    let fx = fixture().await;
    let alice = fx.session("alice", "a").await;
    let room = fx.room("outage-review", "alice").await;
    fx.join(room, "bob").await;
    let first = fx.post(room, "alice", alice, "one", &[]).await;
    let second = fx.post(room, "alice", alice, "two", &[]).await;

    messages::advance_cursor(&fx.store, fx.id, room, "bob", second)
        .await
        .unwrap();
    messages::advance_cursor(&fx.store, fx.id, room, "bob", first)
        .await
        .unwrap();
    assert_eq!(fx.cursor(room, "bob").await, Some(second));

    // It cannot jump past the newest message either, so a later message is
    // never read before it exists.
    messages::advance_cursor(&fx.store, fx.id, room, "bob", second + 1_000_000)
        .await
        .unwrap();
    assert_eq!(fx.cursor(room, "bob").await, Some(second));
    assert!(
        !messages::advance_cursor(&fx.store, fx.id, room, "carol", second)
            .await
            .unwrap()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn auto_archive_and_purge_respect_their_cutoffs() {
    // Arrange: one idle room, one recent, one archived long ago.
    let fx = fixture().await;
    let new = |name| NewRoom {
        name,
        topic: "",
        concept_path: None,
        created_by: "alice",
    };
    let idle = rooms::create(&fx.store, fx.id, &new("idle"), 100, at(-60 * 24 * 40))
        .await
        .unwrap();
    rooms::create(&fx.store, fx.id, &new("recent"), 100, at(-60))
        .await
        .unwrap();
    let alice = fx.session("alice", "a").await;
    fx.post(idle, "alice", alice, "old", &[user_mention("bob")])
        .await;
    // `post` stamps `now()`; age the room by hand.
    sqlx::query("UPDATE catalog.coord_rooms SET last_message_at = $2 WHERE id = $1")
        .bind(idle)
        .bind(at(-60 * 24 * 40))
        .execute(&fx.pool)
        .await
        .unwrap();

    // Act
    let mut tx = fx.store.begin().await.unwrap();
    let none = rooms::auto_archive(&mut tx, at(-60 * 24 * 60), at(0), 10)
        .await
        .unwrap();
    let archived = rooms::auto_archive(&mut tx, at(-60 * 24 * 30), at(0), 10)
        .await
        .unwrap();
    let too_early = rooms::purge_archived(&mut tx, at(-1), 10).await.unwrap();
    let purged = rooms::purge_archived(&mut tx, at(1), 10).await.unwrap();
    tx.commit().await.unwrap();

    // Assert
    assert_eq!((none, archived, too_early, purged), (0, 1, 0, 1));
    let names: Vec<_> = rooms::list(&fx.store, fx.id, "alice")
        .await
        .unwrap()
        .into_iter()
        .map(|room| room.name)
        .collect();
    assert_eq!(names, ["recent"]);
    let rows: (i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM catalog.coord_messages), \
                (SELECT count(*) FROM catalog.coord_mentions), \
                (SELECT count(*) FROM catalog.coord_members WHERE room_id = $1)",
    )
    .bind(idle)
    .fetch_one(&fx.pool)
    .await
    .unwrap();
    assert_eq!(rows, (0, 0, 0), "the purge cascades");
}

// ---- messages ----

#[tokio::test(flavor = "multi_thread")]
async fn posting_never_moves_the_posters_cursor_and_own_messages_are_not_unread() {
    // Arrange: alice's cursor is at bob's first message.
    let fx = fixture().await;
    let alice = fx.session("alice", "a").await;
    let bob = fx.session("bob", "b").await;
    let room = fx.room("outage-review", "alice").await;
    fx.join(room, "bob").await;
    let read = fx.post(room, "bob", bob, "ten", &[]).await;
    messages::advance_cursor(&fx.store, fx.id, room, "alice", read)
        .await
        .unwrap();
    fx.post(room, "bob", bob, "eleven", &[]).await;

    // Act
    fx.post(room, "alice", alice, "twelve", &[]).await;

    // Assert: bob's newer message is still unread for alice; her own is not.
    assert_eq!(fx.cursor(room, "alice").await, Some(read));
    assert_eq!(fx.unread("alice", "outage-review").await, 1);
    assert_eq!(
        fx.unread("bob", "outage-review").await,
        1,
        "only alice's message"
    );
    let notice = fx.notice("alice", alice).await;
    assert_eq!(notice.unread_messages, 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_post_needs_a_member_and_a_live_room() {
    let fx = fixture().await;
    let alice = fx.session("alice", "a").await;
    let room = fx.room("outage-review", "alice").await;
    let new = |user: &'static str, room_id: i64| NewMessage {
        room_id,
        author_user_id: user,
        author_session_id: alice,
        body: "hello",
        mentions: &[],
    };

    let stranger = messages::insert(&fx.store, fx.id, &new("bob", room), now())
        .await
        .unwrap();
    let missing = messages::insert(&fx.store, fx.id, &new("alice", room + 1000), now())
        .await
        .unwrap();
    assert!(rooms::archive(&fx.store, fx.id, room, now()).await.unwrap());
    let archived = messages::insert(&fx.store, fx.id, &new("alice", room), now())
        .await
        .unwrap();

    assert_eq!((stranger, missing, archived), (None, None, None));
    let stored: i64 = sqlx::query_scalar("SELECT count(*) FROM catalog.coord_messages")
        .fetch_one(&fx.pool)
        .await
        .unwrap();
    assert_eq!(stored, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_post_bumps_the_rooms_last_message_time() {
    let fx = fixture().await;
    let alice = fx.session("alice", "a").await;
    let room = fx.room("outage-review", "alice").await;
    let new = NewMessage {
        room_id: room,
        author_user_id: "alice",
        author_session_id: alice,
        body: "hello",
        mentions: &[],
    };

    messages::insert(&fx.store, fx.id, &new, at(7))
        .await
        .unwrap()
        .unwrap();

    let listed = rooms::list(&fx.store, fx.id, "alice").await.unwrap();
    assert_eq!(listed[0].last_message_at, at(7));
}

#[tokio::test(flavor = "multi_thread")]
async fn mentions_drop_self_and_duplicates_and_refuse_dead_sessions() {
    // Arrange
    let fx = fixture().await;
    let alice = fx.session("alice", "a").await;
    let alice_two = fx.session("alice", "a2").await;
    let bob = fx.session("bob", "b").await;
    let room = fx.room("outage-review", "alice").await;

    // Act
    fx.post(
        room,
        "alice",
        alice,
        "hello",
        &[
            user_mention("alice"),
            session_mention("alice", alice),
            session_mention("alice", alice_two),
            user_mention("bob"),
            user_mention("bob"),
            session_mention("bob", bob),
        ],
    )
    .await;
    let too_many: Vec<_> = (0..=crate::coord::MAX_MENTIONS)
        .map(|n| user_mention(&format!("user-{n}")))
        .collect();
    let refused_many = messages::insert(
        &fx.store,
        fx.id,
        &NewMessage {
            room_id: room,
            author_user_id: "alice",
            author_session_id: alice,
            body: "many",
            mentions: &too_many,
        },
        now(),
    )
    .await
    .unwrap_err();
    let dead = messages::insert(
        &fx.store,
        fx.id,
        &NewMessage {
            room_id: room,
            author_user_id: "alice",
            author_session_id: alice,
            body: "dead",
            mentions: &[session_mention("bob", 9_999_999)],
        },
        now(),
    )
    .await
    .unwrap_err();

    // Assert
    let rows: Vec<(String, Option<i64>)> = sqlx::query_as(
        "SELECT target_user_id, target_session_id FROM catalog.coord_mentions ORDER BY 1, 2",
    )
    .fetch_all(&fx.pool)
    .await
    .unwrap();
    assert_eq!(
        rows,
        [
            ("alice".to_string(), Some(alice_two)),
            ("bob".to_string(), Some(bob)),
            ("bob".to_string(), None),
        ],
        "a mention of yourself never notifies you; a duplicate is stored once"
    );
    assert_eq!(refused_many.kind(), "Refused");
    assert_eq!(dead.kind(), "Refused");
    let stored: i64 = sqlx::query_scalar("SELECT count(*) FROM catalog.coord_messages")
        .fetch_one(&fx.pool)
        .await
        .unwrap();
    assert_eq!(stored, 1, "a refused post stores nothing");
}

#[tokio::test(flavor = "multi_thread")]
async fn page_reads_oldest_first_with_the_authors_label_and_mentions_you() {
    // Arrange
    let fx = fixture().await;
    let alice = fx
        .touch(
            &caller("alice", Some("a"), None),
            Some("alice-laptop"),
            None,
            now(),
        )
        .await;
    let bob = fx.session("bob", "b").await;
    let bob_two = fx.session("bob", "b2").await;
    let room = fx.room("outage-review", "alice").await;
    fx.join(room, "bob").await;
    let first = fx
        .post(room, "alice", alice, "one", &[user_mention("bob")])
        .await;
    let second = fx
        .post(
            room,
            "alice",
            alice,
            "two",
            &[session_mention("bob", bob_two)],
        )
        .await;
    let third = fx.post(room, "alice", alice, "three", &[]).await;

    // Act
    let as_bob = fx.read_all(room, "bob", bob).await;
    let as_bob_two = fx.read_all(room, "bob", bob_two).await;
    let request = PageRequest {
        room_id: room,
        after: first,
        limit: 1,
    };
    let viewer = Viewer {
        user_id: "bob",
        session_id: bob,
    };
    let paged = messages::page(&fx.store, fx.id, &request, &viewer)
        .await
        .unwrap();
    let foreign = messages::page(&fx.store, fx.id + 1000, &request, &viewer)
        .await
        .unwrap();

    // Assert
    let ids: Vec<_> = as_bob.iter().map(|m| m.id).collect();
    assert_eq!(ids, [first, second, third]);
    let flags =
        |rows: &[messages::MessageRow]| rows.iter().map(|m| m.mentions_you).collect::<Vec<_>>();
    assert_eq!(
        flags(&as_bob),
        [true, false, false],
        "a session mention is for its session"
    );
    assert_eq!(flags(&as_bob_two), [true, true, false]);
    assert_eq!(as_bob[0].author_label.as_deref(), Some("alice-laptop"));
    assert_eq!(as_bob[0].body, "one");
    assert_eq!(paged.len(), 1, "limited");
    assert_eq!(paged[0].id, second, "after is exclusive");
    assert!(
        foreign.is_empty(),
        "a room of another catalog reads as empty"
    );
    // Once the author's session is gone, the label is too.
    sqlx::query("DELETE FROM catalog.coord_sessions WHERE id = $1")
        .bind(alice)
        .execute(&fx.pool)
        .await
        .unwrap();
    let after_expiry = fx.read_all(room, "bob", bob).await;
    assert_eq!(after_expiry[0].author_label, None);
    assert_eq!(after_expiry[0].author_user_id, "alice");
}

// ---- mentions ----

#[tokio::test(flavor = "multi_thread")]
async fn user_mentions_reach_every_session_and_session_mentions_only_one() {
    // Arrange
    let fx = fixture().await;
    let alice = fx.session("alice", "a").await;
    let one = fx.session("bob", "one").await;
    let two = fx.session("bob", "two").await;
    let room = fx.room("outage-review", "alice").await;
    fx.join(room, "bob").await;
    fx.post(room, "alice", alice, "to the user", &[user_mention("bob")])
        .await;
    fx.post(
        room,
        "alice",
        alice,
        "to two",
        &[session_mention("bob", two)],
    )
    .await;

    // Act
    let for_one = fx.open("bob", one).await;
    let for_two = fx.open("bob", two).await;
    let for_carol = fx.open("carol", one).await;
    let later = mentions::open_for(&fx.store, fx.id, "bob", two, for_two[0].id, 10)
        .await
        .unwrap();
    let limited = mentions::open_for(&fx.store, fx.id, "bob", two, 0, 1)
        .await
        .unwrap();

    // Assert
    let bodies = |rows: &[OpenMention]| rows.iter().map(|m| m.body.clone()).collect::<Vec<_>>();
    assert_eq!(bodies(&for_one), ["to the user"]);
    assert_eq!(bodies(&for_two), ["to the user", "to two"], "oldest first");
    assert!(for_carol.is_empty());
    assert_eq!(bodies(&later), ["to two"], "after is exclusive");
    assert_eq!(limited.len(), 1);
    assert_eq!(for_two[0].room_name, "outage-review");
    assert_eq!(for_two[0].author_user_id, "alice");
    assert_eq!(for_two[1].target_session_id, Some(two));
}

#[tokio::test(flavor = "multi_thread")]
async fn ack_ignores_mentions_that_are_not_the_callers() {
    // Arrange
    let fx = fixture().await;
    let alice = fx.session("alice", "a").await;
    let one = fx.session("bob", "one").await;
    let two = fx.session("bob", "two").await;
    let room = fx.room("outage-review", "alice").await;
    fx.join(room, "bob").await;
    fx.post(room, "alice", alice, "to the user", &[user_mention("bob")])
        .await;
    fx.post(
        room,
        "alice",
        alice,
        "to two",
        &[session_mention("bob", two)],
    )
    .await;
    fx.post(room, "alice", alice, "to alice's other", &[]).await;
    let ids: Vec<i64> = fx.open("bob", two).await.iter().map(|m| m.id).collect();

    // Act
    let by_carol = mentions::ack(&fx.store, fx.id, "carol", alice, &ids, quiet(now()))
        .await
        .unwrap();
    let wrong_session = mentions::ack(&fx.store, fx.id, "bob", one, &ids, quiet(now()))
        .await
        .unwrap();
    let missing = mentions::ack(&fx.store, fx.id, "bob", one, &[9_999_999], quiet(now()))
        .await
        .unwrap();
    let again = mentions::ack(&fx.store, fx.id, "bob", one, &ids, quiet(now()))
        .await
        .unwrap();

    // Assert: session one could ack only the mention of the user, once, and
    // that cleared it for session two too.
    assert_eq!((by_carol, wrong_session, missing, again), (0, 1, 0, 0));
    let left: Vec<_> = fx.open("bob", two).await.iter().map(|m| m.id).collect();
    assert_eq!(left, [ids[1]]);
    assert!(fx.open("bob", one).await.is_empty());
    let all = mentions::ack_all(&fx.store, fx.id, "bob", two, now())
        .await
        .unwrap();
    assert_eq!(all, 1);
    assert!(fx.open("bob", two).await.is_empty());
}

// ---- the piggyback notice ----

#[tokio::test(flavor = "multi_thread")]
async fn pending_notice_reports_each_event_once_per_session() {
    // Arrange
    let fx = fixture().await;
    let alice = fx.session("alice", "a").await;
    let one = fx.session("bob", "one").await;
    let two = fx.session("bob", "two").await;
    let room = fx.room("outage-review", "alice").await;
    fx.join(room, "bob").await;
    fx.post(room, "alice", alice, "first", &[]).await;
    let last = fx
        .post(room, "alice", alice, "second", &[user_mention("bob")])
        .await;

    // Act
    let first = fx.notice("bob", one).await;
    let again = fx.notice("bob", one).await;
    let other_session = fx.notice("bob", two).await;
    fx.post(room, "alice", alice, "third", &[]).await;
    let new_event = fx.notice("bob", one).await;

    // Assert
    assert_eq!(first.new_mentions, 1);
    assert_eq!(first.mention_from_users, ["alice"]);
    assert_eq!(first.mention_rooms, ["outage-review"]);
    assert_eq!((first.unread_messages, first.unread_rooms), (2, 1));
    assert_eq!(first.max_message_id, last);
    assert!(first.max_mention_id > 0);
    let nothing = mentions::PendingNotice {
        new_mentions: 0,
        mention_from_users: vec![],
        mention_rooms: vec![],
        unread_messages: 0,
        unread_rooms: 0,
        max_message_id: 0,
        max_mention_id: 0,
        abandoned_mentions: 0,
    };
    assert_eq!(again, nothing, "announced once");
    assert_eq!(other_session, first, "each session hears it once");
    assert_eq!(new_event.unread_messages, 1);
    assert_eq!(new_event.new_mentions, 0);
    // The user's unread counts and open mentions are untouched by a notice.
    assert_eq!(fx.unread("bob", "outage-review").await, 3);
    assert_eq!(fx.open("bob", one).await.len(), 1);
    // A session that does not exist hears nothing.
    assert_eq!(fx.notice("bob", 9_999_999).await, nothing);
    // Nor does a user for another user's session.
    assert_eq!(fx.notice("carol", one).await, nothing);
}

#[tokio::test(flavor = "multi_thread")]
async fn reading_one_room_does_not_hide_unannounced_events_in_another() {
    // Arrange: bob is in both rooms; alice posts in B (a message and a
    // mention), then more in A, and bob reads A across two pages.
    let fx = fixture().await;
    let alice = fx.session("alice", "a").await;
    let bob = fx.session("bob", "b").await;
    let room_a = fx.room("room-a", "alice").await;
    let room_b = fx.room("room-b", "alice").await;
    fx.join(room_a, "bob").await;
    fx.join(room_b, "bob").await;
    fx.post(room_b, "alice", alice, "in b", &[user_mention("bob")])
        .await;
    for n in 0..5 {
        fx.post(room_a, "alice", alice, &format!("a-{n}"), &[])
            .await;
    }

    // Act
    let mut after = 0;
    for _ in 0..2 {
        let request = PageRequest {
            room_id: room_a,
            after,
            limit: 3,
        };
        let viewer = Viewer {
            user_id: "bob",
            session_id: bob,
        };
        let page = messages::page(&fx.store, fx.id, &request, &viewer)
            .await
            .unwrap();
        after = page.last().unwrap().id;
        messages::advance_cursor(&fx.store, fx.id, room_a, "bob", after)
            .await
            .unwrap();
    }
    let notice = fx.notice("bob", bob).await;

    // Assert
    assert_eq!(notice.unread_messages, 1, "only room B's message");
    assert_eq!(notice.unread_rooms, 1);
    assert_eq!(notice.new_mentions, 1);
    assert_eq!(notice.mention_rooms, ["room-b"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_read_message_is_never_announced() {
    // Arrange
    let fx = fixture().await;
    let alice = fx.session("alice", "a").await;
    let bob = fx.session("bob", "b").await;
    let room = fx.room("outage-review", "alice").await;
    fx.join(room, "bob").await;
    fx.post(room, "alice", alice, "one", &[]).await;
    let mention = fx
        .post(room, "alice", alice, "two", &[user_mention("bob")])
        .await;

    // Act: bob reads everything, then writes something himself.
    messages::advance_cursor(&fx.store, fx.id, room, "bob", mention)
        .await
        .unwrap();
    fx.post(room, "bob", bob, "mine", &[]).await;
    let notice = fx.notice("bob", bob).await;
    let for_alice = fx.notice("alice", alice).await;

    // Assert: a read message and one's own are not announced, but an
    // unacknowledged mention still is, read or not.
    assert_eq!(notice.unread_messages, 0);
    assert_eq!(notice.unread_rooms, 0);
    assert_eq!(notice.new_mentions, 1);
    assert_eq!(
        for_alice.unread_messages, 1,
        "bob's message is new to alice"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_notice_skips_acknowledged_mentions_archived_rooms_and_rooms_not_joined() {
    // Arrange
    let fx = fixture().await;
    let alice = fx.session("alice", "a").await;
    let bob = fx.session("bob", "b").await;
    let joined = fx.room("joined", "alice").await;
    let not_joined = fx.room("not-joined", "alice").await;
    let archived = fx.room("archived", "alice").await;
    fx.join(joined, "bob").await;
    fx.join(archived, "bob").await;
    fx.post(
        joined,
        "alice",
        alice,
        "acknowledged",
        &[user_mention("bob")],
    )
    .await;
    fx.post(not_joined, "alice", alice, "elsewhere", &[]).await;
    fx.post(archived, "alice", alice, "gone", &[]).await;
    assert!(rooms::archive(&fx.store, fx.id, archived, now())
        .await
        .unwrap());
    mentions::ack_all(&fx.store, fx.id, "bob", bob, now())
        .await
        .unwrap();

    // Act
    let notice = fx.notice("bob", bob).await;

    // Assert
    assert_eq!(notice.new_mentions, 0, "acknowledged");
    assert_eq!(
        notice.unread_messages, 1,
        "only the joined, live room's message"
    );
    assert_eq!(notice.unread_rooms, 1);
}

/// Waits until `count` statements that mention `needle` are waiting on a lock.
async fn wait_for_lock_waiters(pool: &PgPool, needle: &str, count: i64) {
    bounded("the statements to queue behind the held row", async {
        loop {
            let waiting: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM pg_stat_activity \
                 WHERE wait_event_type = 'Lock' AND datname = current_database() \
                   AND query LIKE '%' || $1 || '%' AND pid <> pg_backend_pid()",
            )
            .bind(needle)
            .fetch_one(pool)
            .await
            .unwrap();
            if waiting >= count {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn concurrent_notices_for_one_session_announce_an_event_once() {
    // Arrange: three messages and a mention of bob, and bob's session row
    // held by another transaction, so both notices are in flight together.
    let fx = fixture().await;
    let alice = fx.session("alice", "a").await;
    let bob = fx.session("bob", "b").await;
    let room = fx.room("outage-review", "alice").await;
    fx.join(room, "bob").await;
    for n in 0..3 {
        let targets: &[MentionTarget] = if n == 0 { &[user_mention("bob")] } else { &[] };
        fx.post(room, "alice", alice, &format!("m-{n}"), targets)
            .await;
    }
    let mut holder = fx.pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM catalog.coord_sessions WHERE id = $1 FOR NO KEY UPDATE")
        .bind(bob)
        .execute(&mut *holder)
        .await
        .unwrap();

    // Act: queue two notices behind it, then let them go.
    let tasks: Vec<_> = (0..2)
        .map(|_| {
            let store = fx.store.clone();
            let id = fx.id;
            tokio::spawn(async move {
                mentions::pending_notice(&store, id, bob, "bob", quiet(now())).await
            })
        })
        .collect();
    wait_for_lock_waiters(&fx.pool, "noticed_message_id", 2).await;
    holder.rollback().await.unwrap();
    let mut messages_announced = 0;
    let mut mentions_announced = 0;
    for task in tasks {
        let notice = bounded("a notice", task).await.unwrap().unwrap();
        messages_announced += notice.unread_messages;
        mentions_announced += notice.new_mentions;
    }

    // Assert: whichever went second saw the first one's watermark.
    assert_eq!((messages_announced, mentions_announced), (3, 1));
}

#[tokio::test(flavor = "multi_thread")]
async fn the_mention_watermark_only_moves_when_the_page_skipped_nothing() {
    // Arrange: three open mentions of bob, none announced.
    let fx = fixture().await;
    let alice = fx.session("alice", "a").await;
    let bob = fx.session("bob", "b").await;
    let room = fx.room("outage-review", "alice").await;
    fx.join(room, "bob").await;
    for n in 0..3 {
        fx.post(
            room,
            "alice",
            alice,
            &format!("m-{n}"),
            &[user_mention("bob")],
        )
        .await;
    }
    let ids: Vec<i64> = fx.open("bob", bob).await.iter().map(|m| m.id).collect();
    let watermark = || {
        let pool = fx.pool.clone();
        async move {
            sqlx::query_scalar::<_, i64>(
                "SELECT noticed_mention_id FROM catalog.coord_sessions WHERE id = $1",
            )
            .bind(bob)
            .fetch_one(&pool)
            .await
            .unwrap()
        }
    };

    // Act and assert
    // A page that starts above the watermark leaves it where it is.
    let skipped = mentions::advance_noticed(&fx.store, fx.id, bob, "bob", ids[1], ids[2])
        .await
        .unwrap();
    assert!(!skipped);
    assert_eq!(watermark().await, 0);
    // The first page moves it.
    assert!(
        mentions::advance_noticed(&fx.store, fx.id, bob, "bob", 0, ids[1])
            .await
            .unwrap()
    );
    assert_eq!(watermark().await, ids[1]);
    // The continuation, now at the watermark, moves it on.
    assert!(
        mentions::advance_noticed(&fx.store, fx.id, bob, "bob", ids[1], ids[2])
            .await
            .unwrap()
    );
    assert_eq!(watermark().await, ids[2]);
    // It never moves back, and another user's session is never touched.
    mentions::advance_noticed(&fx.store, fx.id, bob, "bob", 0, ids[0])
        .await
        .unwrap();
    assert_eq!(watermark().await, ids[2]);
    assert!(
        !mentions::advance_noticed(&fx.store, fx.id, bob, "carol", 0, 1)
            .await
            .unwrap()
    );
    // The mentions announced by the inbox are not announced again.
    assert_eq!(fx.notice("bob", bob).await.new_mentions, 0);
}

// ---- deletion safety ----

#[tokio::test(flavor = "multi_thread")]
async fn writes_to_a_deleted_catalog_are_refused() {
    // Arrange: a catalog with a session, a room and a message, then deleted.
    let fx = fixture().await;
    let alice = caller("alice", Some("a"), None);
    let session = fx.touch(&alice, None, None, now()).await;
    let room = fx.room("outage-review", "alice").await;
    let message = fx
        .post(room, "alice", session, "hello", &[user_mention("bob")])
        .await;
    sqlx::query("UPDATE catalog.catalog_state SET deleted_at = $2 WHERE id = $1")
        .bind(fx.id)
        .bind(now())
        .execute(&fx.pool)
        .await
        .unwrap();
    let store = &fx.store;
    let id = fx.id;

    // Act
    let mut tx = store.begin().await.unwrap();
    let touched = sessions::touch(&mut tx, id, &alice, None, None, now()).await;
    drop(tx);
    let results = [
        touched.map(|_| ()),
        rooms::create(
            store,
            id,
            &NewRoom {
                name: "new-room",
                topic: "",
                concept_path: None,
                created_by: "alice",
            },
            10,
            now(),
        )
        .await
        .map(|_| ()),
        rooms::archive(store, id, room, now()).await.map(|_| ()),
        rooms::join(store, id, room, "bob", now()).await.map(|_| ()),
        rooms::leave(store, id, room, "alice").await.map(|_| ()),
        messages::insert(
            store,
            id,
            &NewMessage {
                room_id: room,
                author_user_id: "alice",
                author_session_id: session,
                body: "late",
                mentions: &[],
            },
            now(),
        )
        .await
        .map(|_| ()),
        messages::advance_cursor(store, id, room, "alice", message)
            .await
            .map(|_| ()),
        mentions::ack(store, id, "bob", session, &[1], quiet(now()))
            .await
            .map(|_| ()),
        mentions::ack_all(store, id, "bob", session, now())
            .await
            .map(|_| ()),
        mentions::advance_noticed(store, id, session, "alice", 0, 1)
            .await
            .map(|_| ()),
        mentions::pending_notice(store, id, session, "alice", quiet(now()))
            .await
            .map(|_| ()),
    ];

    // Assert
    for (n, result) in results.into_iter().enumerate() {
        let error = result.expect_err(&format!("write {n} was accepted"));
        assert_eq!(error.kind(), "Refused", "write {n}: {error}");
    }
    let messages_left: i64 = sqlx::query_scalar("SELECT count(*) FROM catalog.coord_messages")
        .fetch_one(&fx.pool)
        .await
        .unwrap();
    assert_eq!(messages_left, 1, "nothing was added");
}

#[tokio::test(flavor = "multi_thread")]
async fn prune_queued_behind_a_touch_spares_the_refreshed_session() {
    // Arrange: an expired session with a mention aimed at it, and an
    // uncommitted refresh of it holding its row.
    let fx = fixture().await;
    let alice = fx.session("alice", "a").await;
    let old = fx
        .touch(&caller("bob", Some("old"), None), None, None, at(-60 * 30))
        .await;
    let room = fx.room("outage-review", "alice").await;
    fx.join(room, "bob").await;
    fx.post(
        room,
        "alice",
        alice,
        "to old",
        &[session_mention("bob", old)],
    )
    .await;
    let mut holder = fx.pool.begin().await.unwrap();
    sqlx::query("UPDATE catalog.coord_sessions SET last_seen = $2 WHERE id = $1")
        .bind(old)
        .bind(at(0))
        .execute(&mut *holder)
        .await
        .unwrap();

    // Act: prune selects the old version, then waits on the row.
    let store = fx.store.clone();
    let task = tokio::spawn(async move {
        let mut tx = store.begin().await.unwrap();
        let pruned = sessions::prune(&mut tx, at(-60), 10).await.unwrap();
        tx.commit().await.unwrap();
        pruned
    });
    wait_for_lock_waiters(&fx.pool, "DELETE FROM coord_sessions", 1).await;
    holder.commit().await.unwrap();
    let pruned = bounded("prune", task).await.unwrap();

    // Assert: the refreshed session and its mention survive.
    assert_eq!(pruned, 0);
    assert!(sessions::by_id(&fx.store, fx.id, old)
        .await
        .unwrap()
        .is_some());
    assert_eq!(fx.open("bob", old).await.len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn auto_archive_queued_behind_a_post_spares_the_refreshed_room() {
    // Arrange: an idle room, and an uncommitted post stamping it.
    let fx = fixture().await;
    let idle = rooms::create(
        &fx.store,
        fx.id,
        &NewRoom {
            name: "idle",
            topic: "",
            concept_path: None,
            created_by: "alice",
        },
        100,
        at(-60 * 24 * 40),
    )
    .await
    .unwrap();
    let mut holder = fx.pool.begin().await.unwrap();
    sqlx::query("UPDATE catalog.coord_rooms SET last_message_at = $2 WHERE id = $1")
        .bind(idle)
        .bind(at(0))
        .execute(&mut *holder)
        .await
        .unwrap();

    // Act: auto-archive selects the idle version, then waits on the row.
    let store = fx.store.clone();
    let task = tokio::spawn(async move {
        let mut tx = store.begin().await.unwrap();
        let archived = rooms::auto_archive(&mut tx, at(-60 * 24 * 30), at(0), 10)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        archived
    });
    wait_for_lock_waiters(&fx.pool, "UPDATE coord_rooms SET archived_at", 1).await;
    holder.commit().await.unwrap();
    let archived = bounded("auto_archive", task).await.unwrap();

    // Assert: the refreshed room is still live.
    assert_eq!(archived, 0);
    let names: Vec<_> = rooms::list(&fx.store, fx.id, "alice")
        .await
        .unwrap()
        .into_iter()
        .map(|room| room.name)
        .collect();
    assert_eq!(names, ["idle"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_post_queued_behind_the_room_lock_sees_a_leave_that_committed_meanwhile() {
    // Arrange: bob is a member; the room row is held by another transaction.
    let fx = fixture().await;
    let bob = fx.session("bob", "b").await;
    let room = fx.room("outage-review", "alice").await;
    fx.join(room, "bob").await;
    let mut holder = fx.pool.begin().await.unwrap();
    sqlx::query("UPDATE catalog.coord_rooms SET last_message_at = last_message_at WHERE id = $1")
        .bind(room)
        .execute(&mut *holder)
        .await
        .unwrap();

    // Act: bob's post queues behind the room lock; bob leaves and that
    // commits; then the room lock is released.
    let store = fx.store.clone();
    let catalog_id = fx.id;
    let task = tokio::spawn(async move {
        let new = NewMessage {
            room_id: room,
            author_user_id: "bob",
            author_session_id: bob,
            body: "too late",
            mentions: &[],
        };
        messages::insert(&store, catalog_id, &new, now()).await
    });
    wait_for_lock_waiters(&fx.pool, "UPDATE coord_rooms SET last_message_at", 1).await;
    assert!(rooms::leave(&fx.store, fx.id, room, "bob").await.unwrap());
    holder.commit().await.unwrap();
    let posted = bounded("the post", task).await.unwrap().unwrap();

    // Assert: refused and nothing stored.
    assert_eq!(posted, None);
    let stored: i64 = sqlx::query_scalar("SELECT count(*) FROM catalog.coord_messages")
        .fetch_one(&fx.pool)
        .await
        .unwrap();
    assert_eq!(stored, 0);
}

// ---- the piggyback lookup (Task 9) ----

/// A deadline `ms` from now, which the piggyback lookups bound by.
fn deadline_in(ms: u64) -> tokio::time::Instant {
    tokio::time::Instant::now() + Duration::from_millis(ms)
}

/// Long enough that no bound gives way in a test that is not about it.
const AMPLE_MS: u64 = 60_000;

#[tokio::test(flavor = "multi_thread")]
async fn pending_notice_for_finds_the_session_by_connection_and_announces_once() {
    let f = fixture().await;
    let alice = f.session("alice", "alice-key").await;
    let connection = caller("bob", None, Some("bob-conn"));
    let bob = f.touch(&connection, None, None, now()).await;
    let room = f.room("outage-review", "alice").await;
    f.join(room, "alice").await;
    f.join(room, "bob").await;
    f.post(room, "alice", alice, "hello", &[user_mention("bob")])
        .await;

    let first = bounded(
        "the notice",
        mentions::pending_notice_for(
            &f.store,
            f.id,
            &connection,
            quiet(now()),
            deadline_in(AMPLE_MS),
        ),
    )
    .await
    .unwrap()
    .expect("bob has a session");
    let second = mentions::pending_notice_for(
        &f.store,
        f.id,
        &connection,
        quiet(now()),
        deadline_in(AMPLE_MS),
    )
    .await
    .unwrap()
    .expect("still a session");

    assert_eq!(first.new_mentions, 1);
    assert_eq!(first.mention_from_users, vec!["alice".to_string()]);
    assert_eq!(first.mention_rooms, vec!["outage-review".to_string()]);
    assert_eq!(first.unread_messages, 1);
    assert_eq!(second.new_mentions, 0);
    assert_eq!(second.unread_messages, 0);
    // The same statement as `pending_notice`, so the watermark is shared.
    assert_eq!(f.notice("bob", bob).await.new_mentions, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn pending_notice_for_returns_none_without_a_session_and_creates_none() {
    let f = fixture().await;
    f.session("alice", "alice-key").await;

    let none = mentions::pending_notice_for(
        &f.store,
        f.id,
        &caller("carol", None, Some("carol-conn")),
        quiet(now()),
        deadline_in(AMPLE_MS),
    )
    .await
    .unwrap();
    // A caller whose connection has no row, and another user's explicit key.
    let other_user = mentions::pending_notice_for(
        &f.store,
        f.id,
        &caller("carol", None, Some("alice-key")),
        quiet(now()),
        deadline_in(AMPLE_MS),
    )
    .await
    .unwrap();

    assert_eq!(none, None);
    assert_eq!(other_user, None);
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM catalog.coord_sessions")
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(rows, 1, "no session was created");
}

#[tokio::test(flavor = "multi_thread")]
async fn pending_notice_for_gives_up_at_the_database_when_a_lock_is_held() {
    let f = fixture().await;
    let alice = f.session("alice", "alice-key").await;
    let connection = caller("bob", None, Some("bob-conn"));
    f.touch(&connection, None, None, now()).await;
    let room = f.room("outage-review", "alice").await;
    f.join(room, "alice").await;
    f.join(room, "bob").await;
    f.post(room, "alice", alice, "hello", &[user_mention("bob")])
        .await;
    // Another transaction holds the table, so the lookup cannot proceed.
    let mut holder = f.store.begin().await.unwrap();
    sqlx::query("LOCK TABLE coord_sessions IN ACCESS EXCLUSIVE MODE")
        .execute(&mut holder)
        .await
        .unwrap();

    let blocked = bounded(
        "the bound",
        mentions::pending_notice_for(&f.store, f.id, &connection, quiet(now()), deadline_in(200)),
    )
    .await
    .unwrap_err();
    holder.rollback().await.unwrap();
    let after = mentions::pending_notice_for(
        &f.store,
        f.id,
        &connection,
        quiet(now()),
        deadline_in(AMPLE_MS),
    )
    .await
    .unwrap()
    .expect("a session");

    assert!(crate::stores::bounded::is_timeout(&blocked), "{blocked:?}");
    // The failed attempt rolled back, so the mention is still to be announced.
    assert_eq!(after.new_mentions, 1);
}

/// Each statement of the lookup's transaction is bounded by the time left,
/// not by a bound set once: the catalog lock comes late, then the announce
/// statement blocks, and the transaction still ends before the deadline.
#[tokio::test(flavor = "multi_thread")]
async fn pending_notice_for_ends_before_its_deadline_across_sequential_waits() {
    let f = fixture().await;
    let alice = f.session("alice", "alice-key").await;
    let connection = caller("bob", None, Some("bob-conn"));
    let bob = f.touch(&connection, None, None, now()).await;
    let room = f.room("outage-review", "alice").await;
    f.join(room, "alice").await;
    f.join(room, "bob").await;
    f.post(room, "alice", alice, "hello", &[user_mention("bob")])
        .await;
    // One holder blocks the catalog lock, a second blocks the session row
    // the announce statement updates (the session read does not wait).
    let mut catalog_holder = f.store.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM catalog_state WHERE id = $1 FOR UPDATE")
        .bind(f.id)
        .execute(&mut catalog_holder)
        .await
        .unwrap();
    let mut session_holder = f.store.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM coord_sessions WHERE id = $1 FOR UPDATE")
        .bind(bob)
        .execute(&mut session_holder)
        .await
        .unwrap();
    let release = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(150)).await;
        catalog_holder.rollback().await.unwrap();
    });

    let started = tokio::time::Instant::now();
    let blocked =
        mentions::pending_notice_for(&f.store, f.id, &connection, quiet(now()), deadline_in(250))
            .await
            .unwrap_err();
    let took = started.elapsed();
    release.await.unwrap();
    session_holder.rollback().await.unwrap();
    let after = mentions::pending_notice_for(
        &f.store,
        f.id,
        &connection,
        quiet(now()),
        deadline_in(AMPLE_MS),
    )
    .await
    .unwrap()
    .expect("a session");

    assert!(crate::stores::bounded::is_timeout(&blocked), "{blocked:?}");
    // The lock wait (about 150 ms) plus a fresh full bound for the announce
    // statement would run to 300 ms or more.
    assert!(took < Duration::from_millis(260), "took {took:?}");
    // Nothing was committed, so the mention is still to be announced.
    assert_eq!(after.new_mentions, 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn pending_notice_for_commits_nothing_once_the_deadline_has_passed() {
    let f = fixture().await;
    let alice = f.session("alice", "alice-key").await;
    let connection = caller("bob", None, Some("bob-conn"));
    f.touch(&connection, None, None, now()).await;
    let room = f.room("outage-review", "alice").await;
    f.join(room, "alice").await;
    f.join(room, "bob").await;
    f.post(room, "alice", alice, "hello", &[user_mention("bob")])
        .await;

    let late =
        mentions::pending_notice_for(&f.store, f.id, &connection, quiet(now()), deadline_in(0))
            .await
            .unwrap_err();
    let after = mentions::pending_notice_for(
        &f.store,
        f.id,
        &connection,
        quiet(now()),
        deadline_in(AMPLE_MS),
    )
    .await
    .unwrap()
    .expect("a session");

    assert!(crate::stores::bounded::is_timeout(&late), "{late:?}");
    assert_eq!(after.new_mentions, 1);
}

// ---- credential identities and abandoned mentions (issue #1618) ----

#[tokio::test(flavor = "multi_thread")]
async fn delete_credentials_removes_every_identity_of_those_credentials_in_batches() {
    // Arrange: cred-1 has three identities over two catalogs; cred-2 one.
    let fx = fixture().await;
    let elsewhere = fx.other("other").await;
    fx.touch(&caller("alice", None, None), None, None, now())
        .await;
    fx.touch(&caller("alice", Some("worker"), None), None, None, now())
        .await;
    fx.touch_in(elsewhere, &caller("alice", None, None), None, None, now())
        .await;
    let kept = fx
        .touch(
            &on_credential("alice", "cred-2", None, None),
            None,
            None,
            now(),
        )
        .await;
    let ended = [CREDENTIAL.to_string(), "cred-gone".to_string()];

    // Act
    let mut tx = fx.store.begin().await.unwrap();
    let first = sessions::delete_credentials(&mut tx, &ended, 2)
        .await
        .unwrap();
    let second = sessions::delete_credentials(&mut tx, &ended, 2)
        .await
        .unwrap();
    let none = sessions::delete_credentials(&mut tx, &[], 2).await.unwrap();
    tx.commit().await.unwrap();

    // Assert
    assert_eq!((first, second, none), (2, 1, 0));
    let left: Vec<i64> = sqlx::query_scalar("SELECT id FROM catalog.coord_sessions")
        .fetch_all(&fx.pool)
        .await
        .unwrap();
    assert_eq!(left, [kept]);
}

#[tokio::test(flavor = "multi_thread")]
async fn mention_prune_deletes_only_old_open_mentions() {
    // Arrange: an old message with an open and an acknowledged mention, and a
    // young message with an open one.
    let fx = fixture().await;
    let alice = fx.session("alice", "a").await;
    let bob = fx.session("bob", "b").await;
    let room = fx.room("outage-review", "alice").await;
    fx.join(room, "bob").await;
    let insert = |body: &'static str, when: DateTime<Utc>| {
        let store = fx.store.clone();
        let id = fx.id;
        async move {
            let targets = [user_mention("bob")];
            let new = NewMessage {
                room_id: room,
                author_user_id: "alice",
                author_session_id: alice,
                body,
                mentions: &targets,
            };
            messages::insert(&store, id, &new, when)
                .await
                .unwrap()
                .unwrap()
        }
    };
    insert("old", at(-60 * 24 * 40)).await;
    insert("old too", at(-60 * 24 * 40)).await;
    insert("young", at(-60)).await;
    let acked = fx.open("bob", bob).await[1].id;
    mentions::ack(&fx.store, fx.id, "bob", bob, &[acked], quiet(now()))
        .await
        .unwrap();

    // Act
    let mut tx = fx.store.begin().await.unwrap();
    let pruned = mentions::prune(&mut tx, at(-60 * 24 * 30), 10)
        .await
        .unwrap();
    tx.commit().await.unwrap();

    // Assert: the old open one went; the acknowledged and young ones stayed.
    assert_eq!(pruned, 1);
    let left: Vec<(String, bool)> = sqlx::query_as(
        "SELECT m.body, n.acknowledged_at IS NOT NULL FROM catalog.coord_mentions n \
         JOIN catalog.coord_messages m ON m.id = n.message_id ORDER BY n.id",
    )
    .fetch_all(&fx.pool)
    .await
    .unwrap();
    assert_eq!(
        left,
        [("old too".to_string(), true), ("young".to_string(), false)]
    );
}

/// Bob's `old` session, last seen 25 hours ago, and his `live` one; alice
/// mentions `old`. Returns `(old, live, room)`.
async fn bob_left_a_session(fx: &Fixture) -> (i64, i64, i64) {
    let old = fx
        .touch(&caller("bob", Some("old"), None), None, None, at(-60 * 25))
        .await;
    let live = fx.session("bob", "live").await;
    let alice = fx.session("alice", "a").await;
    let room = fx.room("outage-review", "alice").await;
    fx.join(room, "bob").await;
    fx.post(
        room,
        "alice",
        alice,
        "to old",
        &[session_mention("bob", old)],
    )
    .await;
    (old, live, room)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_quiet_sessions_mention_is_announced_once_to_the_users_other_sessions() {
    // Arrange
    let fx = fixture().await;
    let (old, live, _) = bob_left_a_session(&fx).await;

    // Act
    let listed = mentions::abandoned_for(&fx.store, fx.id, "bob", live, quiet(now()), 10)
        .await
        .unwrap();
    let first = fx.notice("bob", live).await;
    let again = fx.notice("bob", live).await;

    // Assert
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].mention.target_session_id, Some(old));
    assert_eq!(listed[0].mention.body, "to old");
    assert_eq!(listed[0].quiet_since, at(-60 * 25));
    assert_eq!(listed[0].addressed_label, sessions::DEFAULT_LABEL);
    assert_eq!(first.abandoned_mentions, 1);
    assert_eq!(first.new_mentions, 0, "not a mention of this session");
    assert_eq!(again.abandoned_mentions, 0, "announced once");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_active_targets_mention_and_another_users_session_are_not_abandoned() {
    // Arrange: the target was seen an hour ago, well inside `abandoned_after`.
    let fx = fixture().await;
    let recent = fx
        .touch(&caller("bob", Some("recent"), None), None, None, at(-60))
        .await;
    let live = fx.session("bob", "live").await;
    let carol = fx.session("carol", "c").await;
    let alice = fx.session("alice", "a").await;
    let room = fx.room("outage-review", "alice").await;
    fx.join(room, "bob").await;
    fx.post(
        room,
        "alice",
        alice,
        "to recent",
        &[session_mention("bob", recent)],
    )
    .await;
    let old = fx
        .touch(&caller("bob", Some("old"), None), None, None, at(-60 * 25))
        .await;
    fx.post(
        room,
        "alice",
        alice,
        "to old",
        &[session_mention("bob", old)],
    )
    .await;

    // Act
    let for_live = fx.notice("bob", live).await;
    let for_carol = fx.notice("carol", carol).await;
    let for_old = mentions::abandoned_for(&fx.store, fx.id, "bob", old, quiet(now()), 10)
        .await
        .unwrap();

    // Assert: only the quiet session's mention, and only to bob's others.
    assert_eq!(for_live.abandoned_mentions, 1);
    assert_eq!(for_carol.abandoned_mentions, 0);
    assert!(for_old.is_empty(), "a session is not told of its own");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_session_that_comes_back_and_goes_quiet_again_is_announced_again() {
    // Arrange: announced once, then the old session comes back and is
    // mentioned again.
    let fx = fixture().await;
    let (old, live, room) = bob_left_a_session(&fx).await;
    assert_eq!(fx.notice("bob", live).await.abandoned_mentions, 1);
    fx.touch(&caller("bob", Some("old"), None), None, None, now())
        .await;
    let alice = fx.session("alice", "a").await;
    fx.post(
        room,
        "alice",
        alice,
        "to old again",
        &[session_mention("bob", old)],
    )
    .await;

    // Act: while it is active, nothing; a day and more later, both again.
    let while_back = mentions::pending_notice(&fx.store, fx.id, live, "bob", quiet(at(60)))
        .await
        .unwrap();
    let quiet_again = mentions::pending_notice(&fx.store, fx.id, live, "bob", quiet(at(60 * 26)))
        .await
        .unwrap();

    // Assert
    assert_eq!(while_back.abandoned_mentions, 0);
    assert_eq!(quiet_again.abandoned_mentions, 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn ack_by_id_clears_a_quiet_sessions_mention_but_ack_all_leaves_it() {
    // Arrange
    let fx = fixture().await;
    let (_, live, _) = bob_left_a_session(&fx).await;
    let listed = mentions::abandoned_for(&fx.store, fx.id, "bob", live, quiet(now()), 10)
        .await
        .unwrap();
    let id = listed[0].mention.id;

    // Act
    let by_all = mentions::ack_all(&fx.store, fx.id, "bob", live, now())
        .await
        .unwrap();
    let by_carol = mentions::ack(&fx.store, fx.id, "carol", live, &[id], quiet(now()))
        .await
        .unwrap();
    let too_early = mentions::ack(&fx.store, fx.id, "bob", live, &[id], quiet(at(-60 * 2)))
        .await
        .unwrap();
    let by_id = mentions::ack(&fx.store, fx.id, "bob", live, &[id], quiet(now()))
        .await
        .unwrap();

    // Assert: `all` and other people leave it; by id, once quiet, it clears.
    assert_eq!((by_all, by_carol, too_early, by_id), (0, 0, 0, 1));
    assert!(
        mentions::abandoned_for(&fx.store, fx.id, "bob", live, quiet(now()), 10)
            .await
            .unwrap()
            .is_empty()
    );
}

// ---- mentions of a deleted identity (review of PR #1621) ----

/// Bob's `target` identity is mentioned and bob as a whole is mentioned
/// after it, and bob's `live` identity's mention watermark is then moved past
/// both (as `inbox` listing its own mentions does), without its watermark for
/// mentions left behind. Returns the mention of `target`.
async fn mention_then_pass_the_watermark(fx: &Fixture, target: i64, live: i64) -> i64 {
    let alice = fx.session("alice", "a").await;
    let room = fx.room("outage-review", "alice").await;
    fx.join(room, "bob").await;
    fx.post(
        room,
        "alice",
        alice,
        "to target",
        &[session_mention("bob", target)],
    )
    .await;
    fx.post(room, "alice", alice, "to bob", &[user_mention("bob")])
        .await;
    let open = fx.open("bob", target).await;
    let to_target = open
        .iter()
        .find(|mention| mention.target_session_id == Some(target))
        .expect("the target's mention")
        .id;
    let last = fx.open("bob", live).await.last().expect("bob's mention").id;
    assert!(last > to_target);
    assert!(
        mentions::advance_noticed(&fx.store, fx.id, live, "bob", 0, last)
            .await
            .unwrap()
    );
    to_target
}

#[tokio::test(flavor = "multi_thread")]
async fn an_active_identitys_mention_is_announced_once_when_its_credential_ends() {
    // Arrange: bob's active identity on cred-2 is mentioned; bob's live
    // identity's mention watermark is already past that mention.
    let fx = fixture().await;
    let target = fx
        .touch(
            &on_credential("bob", "cred-2", None, None),
            None,
            None,
            now(),
        )
        .await;
    let live = fx.session("bob", "live").await;
    let mention = mention_then_pass_the_watermark(&fx, target, live).await;
    assert_eq!(fx.notice("bob", live).await.abandoned_mentions, 0, "active");

    // Act: cred-2 is revoked; the prune deletes its identity.
    let mut tx = fx.store.begin().await.unwrap();
    let deleted = sessions::delete_credentials(&mut tx, &["cred-2".to_string()], 10)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let first = fx.notice("bob", live).await;
    let again = fx.notice("bob", live).await;

    // Assert: told once, as a mention left for another identity; listed with
    // bob's own mentions, with the time it was left.
    assert_eq!(deleted, 1);
    assert_eq!((first.abandoned_mentions, first.new_mentions), (1, 0));
    assert_eq!((again.abandoned_mentions, again.new_mentions), (0, 0));
    let listed = fx.open("bob", live).await;
    let orphan = listed
        .iter()
        .find(|open| open.id == mention)
        .expect("listed");
    assert_eq!(orphan.target_session_id, None);
    assert!(orphan.orphan_seq.is_some());
    assert!(listed
        .iter()
        .all(|open| open.id == mention || open.orphan_seq.is_none()));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_idle_identitys_mention_is_announced_once_when_it_expires() {
    // Arrange: bob's identity was last seen 31 days ago, so idle expiry
    // deletes it; bob's live identity's mention watermark is past its mention,
    // which was never announced as left behind.
    let fx = fixture().await;
    let target = fx
        .touch(
            &caller("bob", Some("idle"), None),
            None,
            None,
            at(-60 * 24 * 31),
        )
        .await;
    let live = fx.session("bob", "live").await;
    mention_then_pass_the_watermark(&fx, target, live).await;

    // Act
    let mut tx = fx.store.begin().await.unwrap();
    let deleted = sessions::prune(&mut tx, at(-60 * 24 * 30), 10)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let first = fx.notice("bob", live).await;
    let again = fx.notice("bob", live).await;

    // Assert
    assert_eq!(deleted, 1);
    assert_eq!((first.abandoned_mentions, first.new_mentions), (1, 0));
    assert_eq!((again.abandoned_mentions, again.new_mentions), (0, 0));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_mention_told_as_left_on_a_quiet_identity_is_not_told_again_when_it_is_deleted() {
    // Arrange: the quiet identity's mention is announced to bob's live
    // identity as left behind, before idle expiry deletes it.
    let fx = fixture().await;
    let target = fx
        .touch(
            &caller("bob", Some("idle"), None),
            None,
            None,
            at(-60 * 24 * 31),
        )
        .await;
    let live = fx.session("bob", "live").await;
    mention_then_pass_the_watermark(&fx, target, live).await;
    assert_eq!(fx.notice("bob", live).await.abandoned_mentions, 1);

    // Act: idle expiry deletes it an hour later.
    let mut tx = fx.store.begin().await.unwrap();
    let deleted = sessions::prune(&mut tx, at(60 - 60 * 24 * 30), 10)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let after = mentions::pending_notice(&fx.store, fx.id, live, "bob", quiet(at(60)))
        .await
        .unwrap();

    // Assert: it keeps the time it was told at, not the deletion's.
    assert_eq!(deleted, 1);
    assert_eq!((after.abandoned_mentions, after.new_mentions), (0, 0));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_acknowledged_mention_is_not_stamped_when_its_identity_is_deleted() {
    // Arrange: the mention of bob's cred-2 identity is acknowledged.
    let fx = fixture().await;
    let target = fx
        .touch(
            &on_credential("bob", "cred-2", None, None),
            None,
            None,
            now(),
        )
        .await;
    let live = fx.session("bob", "live").await;
    let mention = mention_then_pass_the_watermark(&fx, target, live).await;
    sqlx::query("UPDATE catalog.coord_mentions SET acknowledged_at = $2 WHERE id = $1")
        .bind(mention)
        .bind(now())
        .execute(&fx.pool)
        .await
        .unwrap();

    // Act
    let mut tx = fx.store.begin().await.unwrap();
    sessions::delete_credentials(&mut tx, &["cred-2".to_string()], 10)
        .await
        .unwrap();
    tx.commit().await.unwrap();

    // Assert
    let stamped: Option<i64> =
        sqlx::query_scalar("SELECT orphan_seq FROM catalog.coord_mentions WHERE id = $1")
            .bind(mention)
            .fetch_one(&fx.pool)
            .await
            .unwrap();
    assert_eq!(stamped, None);
    assert_eq!(fx.notice("bob", live).await.abandoned_mentions, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_deleted_identitys_new_mention_is_counted_once_not_also_as_a_mention_of_the_user() {
    // Arrange: bob's live identity has been told nothing yet.
    let fx = fixture().await;
    let target = fx
        .touch(
            &on_credential("bob", "cred-2", None, None),
            None,
            None,
            now(),
        )
        .await;
    let live = fx.session("bob", "live").await;
    let alice = fx.session("alice", "a").await;
    let room = fx.room("outage-review", "alice").await;
    fx.join(room, "bob").await;
    fx.post(
        room,
        "alice",
        alice,
        "to target",
        &[session_mention("bob", target)],
    )
    .await;

    // Act
    let mut tx = fx.store.begin().await.unwrap();
    sessions::delete_credentials(&mut tx, &["cred-2".to_string()], 10)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let first = fx.notice("bob", live).await;
    let again = fx.notice("bob", live).await;

    // Assert
    assert_eq!((first.abandoned_mentions, first.new_mentions), (1, 0));
    assert_eq!((again.abandoned_mentions, again.new_mentions), (0, 0));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_deletion_batch_committed_after_a_notice_is_still_announced() {
    // Arrange: two of bob's active identities, on cred-2 and cred-3, are
    // mentioned; both credentials end in one prune pass.
    let fx = fixture().await;
    let first_target = fx
        .touch(
            &on_credential("bob", "cred-2", None, None),
            None,
            None,
            now(),
        )
        .await;
    let second_target = fx
        .touch(
            &on_credential("bob", "cred-3", None, None),
            None,
            None,
            now(),
        )
        .await;
    let live = fx.session("bob", "live").await;
    let alice = fx.session("alice", "a").await;
    let room = fx.room("outage-review", "alice").await;
    fx.join(room, "bob").await;
    for target in [first_target, second_target] {
        fx.post(
            room,
            "alice",
            alice,
            "to target",
            &[session_mention("bob", target)],
        )
        .await;
    }
    let ended = ["cred-2".to_string(), "cred-3".to_string()];
    let batch = || async {
        let mut tx = fx.store.begin().await.unwrap();
        let deleted = sessions::delete_credentials(&mut tx, &ended, 1)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        deleted
    };

    // Act: the first batch commits, bob's live identity is told, then the
    // second batch commits, in the same pass (one clock).
    let first_batch = batch().await;
    let between = fx.notice("bob", live).await;
    let second_batch = batch().await;
    let after = fx.notice("bob", live).await;
    let again = fx.notice("bob", live).await;

    // Assert: each batch's mention is told once.
    assert_eq!((first_batch, second_batch), (1, 1));
    assert_eq!(between.abandoned_mentions, 1);
    assert_eq!(after.abandoned_mentions, 1, "the second batch is told too");
    assert_eq!(again.abandoned_mentions, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn identity_deletions_stamp_one_at_a_time_until_commit() {
    // Arrange: two of bob's identities on credentials that end; a first
    // deletion has stamped and not committed.
    let fx = fixture().await;
    for credential in ["cred-2", "cred-3"] {
        fx.touch(
            &on_credential("bob", credential, None, None),
            None,
            None,
            now(),
        )
        .await;
    }
    let mut first = fx.store.begin().await.unwrap();
    sessions::delete_credentials(&mut first, &["cred-2".to_string()], 10)
        .await
        .unwrap();

    // Act: a second deletion waits for it, so it times out here.
    let mut second = fx.store.begin().await.unwrap();
    sqlx::query("SET LOCAL lock_timeout = '200ms'")
        .execute(&mut second)
        .await
        .unwrap();
    let blocked = sessions::delete_credentials(&mut second, &["cred-3".to_string()], 10).await;
    second.rollback().await.unwrap();
    first.commit().await.unwrap();
    let mut retry = fx.store.begin().await.unwrap();
    let deleted = sessions::delete_credentials(&mut retry, &["cred-3".to_string()], 10)
        .await
        .unwrap();
    retry.commit().await.unwrap();

    // Assert: stamps cannot commit out of their sequence order.
    assert!(blocked.is_err(), "a second deletion ran beside the first");
    assert_eq!(deleted, 1);
}
