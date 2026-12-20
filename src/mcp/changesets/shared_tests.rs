//! A changeset belongs to the user who opened it (issues #1344 and #1350), and
//! the admin lint override (issue #1344).
//!
//! Any credential of that user resolves it for every operation that takes a
//! changeset handle (reads through it, edits, `discard`, `revert`,
//! `pending_changes`, `publish`, `lint`), limited by that credential's own
//! access to the catalog. Another user's credential gets `UnknownChangeset`,
//! as for a made-up handle. `publish` takes an admin-only `override_lint`
//! that waives lint errors and nothing else.

use super::*;

use chrono::Utc;

use crate::config::Config;
use crate::mcp::documents::{get_concept, GetConceptParams};
use crate::mcp::reports::{
    links, lint_report, open_questions, CatalogParam, LinksParams, LintParams,
};
use crate::mcp::testing::{
    app_with, cached_principal, context, open, pending_entry, principal_as, store_key,
    stored_secret_of, PendingEdit, TestApp,
};
use crate::mcp::writes::{replace_body, ReplaceBodyParams};
use crate::store::changesets::ChangesetState;

/// Both catalogs, `pg` first so it is the default.
const BOTH: &[&str] = &["pg", "work"];
const NOTE: &str = "---\ntype: Note\ntitle: A\ndescription: A note.\n---\n# A\n";
/// A new concept whose link goes nowhere: lint refuses it.
const BROKEN: &str =
    "---\ntype: Note\ntitle: B\ndescription: B.\n---\n# B\n\nSee [gone](/gone.md).\n";
/// A new concept that is lint-clean.
const FINE: &str = "---\ntype: Note\ntitle: C\ndescription: C.\n---\n# C\n\nFine.\n";

/// `pg` and `work`, the users alice (an admin user, carol, and bob) and
/// their credentials.
struct World {
    test: TestApp,
    /// alice's write key that opens changesets (the claude.ai connection).
    laptop: ToolContext,
    /// alice's other write key (the Claude Code connection).
    phone: ToolContext,
    /// alice's read key.
    viewer: ToolContext,
    /// alice's write key that reaches only `work`.
    work_only: ToolContext,
    /// bob's write key on every catalog.
    bob: ToolContext,
    /// carol's admin key.
    carol: ToolContext,
    /// A key no user owns, with write access.
    legacy: ToolContext,
}

async fn world() -> World {
    let test = app_with(
        &[("pg", &[("a.md", NOTE)]), ("work", &[])],
        Config::default(),
    )
    .await;
    let pool = test.app.accounts().executor();
    crate::db::another_user(pool, "bob").await;
    crate::db::another_user(pool, "carol").await;
    async fn key(
        test: &TestApp,
        user: &str,
        name: &str,
        access: Access,
        reach: &[&str],
    ) -> ToolContext {
        let secret = stored_secret_of(test, user, name, access, reach, false).await;
        context(test, cached_principal(test, &secret).await, None)
    }
    let user = crate::db::TEST_USER;
    let world = World {
        laptop: key(&test, user, "laptop", Access::Write, BOTH).await,
        phone: key(&test, user, "phone", Access::Write, BOTH).await,
        viewer: key(&test, user, "viewer", Access::Read, BOTH).await,
        work_only: key(&test, user, "work-only", Access::Write, &["work"]).await,
        bob: key(&test, "bob", "bob-key", Access::Write, BOTH).await,
        carol: key(&test, "carol", "carol-key", Access::Admin, BOTH).await,
        legacy: {
            store_key(&test, "legacy").await;
            context(
                &test,
                principal_as("legacy", Access::Write, &[], Some("pg")),
                None,
            )
        },
        test,
    };
    world
}

/// A changeset `opener` opens with one new file in it.
async fn draft(world: &World, opener: &ToolContext, path: &str, text: &str) -> String {
    let handle = open(opener).await;
    let edit = PendingEdit {
        path,
        text: Some(text),
        at: Utc::now(),
    };
    pending_entry(&world.test, &handle, &edit).await;
    handle
}

fn publish_params(handle: &str, override_lint: bool) -> PublishParams {
    PublishParams {
        message: "Recovered".to_string(),
        changeset: handle.to_string(),
        override_lint,
    }
}

fn pending(handle: &str) -> PendingParams {
    PendingParams {
        changeset: handle.to_string(),
    }
}

async fn write_to(ctx: &ToolContext, handle: &str, path: &str) -> Result<(), OkfError> {
    let params = ReplaceBodyParams {
        path: path.to_string(),
        body: "Concurrent.\n".to_string(),
        expected_revision: None,
        changeset: handle.to_string(),
    };
    replace_body(ctx, params).await.map(drop)
}

fn edit_params(handle: &str) -> ReplaceBodyParams {
    ReplaceBodyParams {
        path: "/b.md".to_string(),
        body: "Changed.\n".to_string(),
        expected_revision: None,
        changeset: handle.to_string(),
    }
}

fn links_through(handle: &str) -> LinksParams {
    LinksParams {
        catalog: None,
        changeset: Some(handle.to_string()),
        mentions: Some(false),
    }
}

fn handles(listed: &Listed) -> Vec<&str> {
    listed
        .changesets
        .iter()
        .map(|changeset| changeset.changeset.as_str())
        .collect()
}

fn all() -> ListParams {
    ListParams { catalog: None }
}

/// The changeset's state and entry paths, read from the store.
async fn state_of(world: &World, handle: &str) -> (ChangesetState, Vec<String>) {
    let row = crate::mcp::testing::changeset_row(&world.test, handle).await;
    let db = world.test.app.main_db().await;
    let entries = crate::store::changesets::entries(db.executor(), row.id)
        .await
        .expect("read the entries");
    (row.state, entries.into_iter().map(|e| e.path).collect())
}

/// Whether `path` is published in `pg`.
async fn is_published(world: &World, path: &str) -> bool {
    let state = world.test.app.catalog("pg").await.unwrap().expect("pg");
    state.current().snapshot().get(path).is_some()
}

/// The `(actor, user_id, message)` of the revision of `path` in `pg`.
async fn revision_of(world: &World, path: &str) -> (String, Option<String>, String) {
    let accounts = world.test.app.accounts().executor();
    sqlx::query_as(
        "SELECT actor, user_id, message FROM catalog.revisions \
         WHERE catalog_id = $1 AND path = $2 AND revision = 1",
    )
    .bind(crate::db::catalog_id(accounts, "pg").await)
    .bind(path)
    .fetch_one(&crate::db::store_pool(accounts))
    .await
    .expect("the revision exists")
}

/// Alice's other write credential resolves the handle for every operation,
/// as the opening key does; her read key reads it and is refused writes
/// with `Forbidden` (its own access limits it).
#[tokio::test(flavor = "multi_thread")]
async fn the_users_other_credential_resolves_it_for_every_operation() {
    let world = world().await;
    let handle = draft(&world, &world.laptop, "b.md", FINE).await;

    let read = world.phone.changeset(&handle, Access::Read).await;
    let write = world.phone.changeset(&handle, Access::Write).await;
    let pinned = world.phone.pin(Some(&handle)).await;
    let viewer_read = world.viewer.changeset(&handle, Access::Read).await;
    let viewer_pin = world.viewer.pin(Some(&handle)).await;
    let viewer_write = world.viewer.changeset(&handle, Access::Write).await;

    assert_eq!(read.unwrap().row.handle, handle);
    assert_eq!(write.unwrap().row.handle, handle);
    assert_eq!(pinned.unwrap().unwrap().row.handle, handle);
    assert_eq!(viewer_read.unwrap().row.handle, handle);
    assert!(viewer_pin.unwrap().is_some());
    assert_eq!(viewer_write.unwrap_err().kind(), "Forbidden");
}

/// The other credential edits, reverts and discards the changeset, as the
/// opening key may.
#[tokio::test(flavor = "multi_thread")]
async fn the_users_other_credential_edits_reverts_and_discards() {
    let world = world().await;
    let handle = draft(&world, &world.laptop, "b.md", FINE).await;

    replace_body(
        &world.phone,
        ReplaceBodyParams {
            path: "/b.md".to_string(),
            body: "Changed.\n".to_string(),
            expected_revision: None,
            changeset: handle.clone(),
        },
    )
    .await
    .unwrap();
    revert(
        &world.phone,
        RevertParams {
            path: "/a.md".to_string(),
            revision: 1,
            expected_revision: None,
            changeset: handle.clone(),
        },
    )
    .await
    .unwrap();
    let (state, paths) = state_of(&world, &handle).await;
    assert_eq!(state, ChangesetState::Open);
    assert!(paths.contains(&"b.md".to_string()) && paths.contains(&"a.md".to_string()));

    discard(
        &world.phone,
        DiscardParams {
            paths: None,
            changeset: handle.clone(),
        },
    )
    .await
    .unwrap();
    assert_eq!(state_of(&world, &handle).await.0, ChangesetState::Discarded);
    // Closing another key's changeset is recorded, as its user's other key.
    let closed = crate::store::audit::testing::entries(
        world.test.app.accounts().executor(),
        "catalog.changeset_discarded",
    )
    .await;
    assert_eq!(closed.len(), 1, "{closed:?}");
    assert_eq!(closed[0].details["reason"], "same_user");
}

/// The read key of the same user cannot write: its own access limits it.
#[tokio::test(flavor = "multi_thread")]
async fn the_users_read_key_cannot_edit_or_discard_it() {
    let world = world().await;
    let handle = draft(&world, &world.laptop, "b.md", FINE).await;

    let written = replace_body(
        &world.viewer,
        ReplaceBodyParams {
            path: "/b.md".to_string(),
            body: "Changed.\n".to_string(),
            expected_revision: None,
            changeset: handle.clone(),
        },
    )
    .await;
    let discarded = discard(
        &world.viewer,
        DiscardParams {
            paths: None,
            changeset: handle.clone(),
        },
    )
    .await;

    assert_eq!(written.unwrap_err().kind(), "Forbidden");
    assert_eq!(discarded.unwrap_err().kind(), "Forbidden");
    assert_eq!(
        state_of(&world, &handle).await,
        (ChangesetState::Open, vec!["b.md".to_string()])
    );
}

/// Two of the user's connections edit one changeset at once: the writes take
/// turns on the changeset's queue and row lock, so both land, as two
/// connections of one key do.
#[tokio::test(flavor = "multi_thread")]
async fn two_connections_of_one_user_edit_one_changeset_at_once() {
    let world = world().await;
    let handle = draft(&world, &world.laptop, "b.md", FINE).await;
    let (one, two) = tokio::time::timeout(std::time::Duration::from_secs(30), async {
        tokio::join!(
            write_to(&world.laptop, &handle, "/b.md"),
            write_to(&world.phone, &handle, "/a.md")
        )
    })
    .await
    .expect("both writes finish within 30 s");

    one.unwrap();
    two.unwrap();
    let (state, mut paths) = state_of(&world, &handle).await;
    paths.sort();
    assert_eq!(state, ChangesetState::Open);
    assert_eq!(paths, ["a.md", "b.md"]);
}

/// Everyone else gets `UnknownChangeset`, indistinguishable from a
/// made-up handle, for every operation: another user with write access, a
/// key outside the catalog, and a key no user owns.
#[tokio::test(flavor = "multi_thread")]
async fn nobody_else_resolves_it() {
    let world = world().await;
    let handle = draft(&world, &world.laptop, "b.md", FINE).await;
    let made_up = "00000000-0000-4000-8000-000000000000";

    for (who, ctx) in [
        ("bob", &world.bob),
        ("work_only", &world.work_only),
        ("legacy", &world.legacy),
    ] {
        for access in [Access::Read, Access::Write] {
            let refused = ctx.changeset(&handle, access).await.expect_err(who);
            let fake = ctx.changeset(made_up, access).await.expect_err(who);
            assert_eq!(refused.kind(), "UnknownChangeset", "{who}");
            assert_eq!(
                refused.to_string().replace(&handle, made_up),
                fake.to_string(),
                "{who}: the answer differs from a made-up handle's"
            );
        }
        let inspected = pending_changes(ctx, pending(&handle)).await.unwrap_err();
        let published = publish(ctx, publish_params(&handle, false))
            .await
            .unwrap_err();
        assert_eq!(inspected.kind(), "UnknownChangeset", "{who}");
        assert_eq!(published.kind(), "UnknownChangeset", "{who}");
        // The edit tools, discard, revert and the reads give the same answer.
        let written = replace_body(ctx, edit_params(&handle)).await.unwrap_err();
        let discarded = discard(
            ctx,
            DiscardParams {
                paths: None,
                changeset: handle.clone(),
            },
        )
        .await
        .unwrap_err();
        let read = links(ctx, links_through(&handle)).await.unwrap_err();
        for (what, refused) in [("write", written), ("discard", discarded), ("read", read)] {
            assert_eq!(refused.kind(), "UnknownChangeset", "{who} {what}");
        }
        assert!(
            handles(&list_changesets(ctx, all()).await.unwrap()).is_empty(),
            "{who}"
        );
        let named = ListParams {
            catalog: Some("pg".to_string()),
        };
        // The key outside the catalog is refused the name, the others see nothing.
        if let Ok(listed) = list_changesets(ctx, named).await {
            assert!(handles(&listed).is_empty(), "{who}");
        }
    }
    assert_eq!(
        state_of(&world, &handle).await,
        (ChangesetState::Open, vec!["b.md".to_string()])
    );
}

/// An ownerless key keeps today's rule: it resolves only its own handles.
#[tokio::test(flavor = "multi_thread")]
async fn a_key_no_user_owns_keeps_the_owning_key_rule() {
    let world = world().await;
    let own = draft(&world, &world.legacy, "b.md", FINE).await;

    let mine = world.legacy.changeset(&own, Access::Write).await;
    let theirs = world.laptop.changeset(&own, Access::Write).await;
    let listed = list_changesets(&world.legacy, all()).await.unwrap();
    let users = list_changesets(&world.laptop, all()).await.unwrap();

    assert!(mine.is_ok());
    assert_eq!(theirs.unwrap_err().kind(), "UnknownChangeset");
    assert_eq!(handles(&listed), [own.as_str()]);
    assert!(listed.changesets[0].own);
    assert!(handles(&users).is_empty());
}

/// The listing agrees with the boundary: the user's other credentials see
/// it (not `own`), an admin sees everything, nobody else sees it, and a
/// connection list that leaves the catalog out hides it.
#[tokio::test(flavor = "multi_thread")]
async fn the_listing_follows_the_same_boundary() {
    let world = world().await;
    let handle = draft(&world, &world.laptop, "b.md", FINE).await;
    let bobs = draft(&world, &world.bob, "c.md", FINE).await;
    let on_work_only = context(
        &world.test,
        principal_as("phone", Access::Write, &[], Some("pg")),
        Some(&["work"]),
    );

    let by_phone = list_changesets(&world.phone, all()).await.unwrap();
    let named = list_changesets(
        &world.phone,
        ListParams {
            catalog: Some("pg".to_string()),
        },
    )
    .await
    .unwrap();
    let by_laptop = list_changesets(&world.laptop, all()).await.unwrap();
    let by_admin = list_changesets(&world.carol, all()).await.unwrap();
    let by_bob = list_changesets(&world.bob, all()).await.unwrap();
    let by_viewer = list_changesets(&world.viewer, all()).await.unwrap();

    assert_eq!(handles(&by_phone), [handle.as_str()]);
    assert!(!by_phone.changesets[0].own);
    assert_eq!(by_phone.changesets[0].key_name.as_deref(), Some("laptop"));
    assert_eq!(by_phone.changesets[0].paths, ["/b.md"]);
    assert_eq!(handles(&named), [handle.as_str()]);
    assert_eq!(handles(&by_laptop), [handle.as_str()]);
    assert!(by_laptop.changesets[0].own);
    let mut admin_sees = handles(&by_admin);
    admin_sees.sort_unstable();
    let mut both = vec![handle.as_str(), bobs.as_str()];
    both.sort_unstable();
    assert_eq!(admin_sees, both);
    assert_eq!(handles(&by_bob), [bobs.as_str()]);
    // The read key reaches the catalog, so it lists what its user opened.
    assert_eq!(handles(&by_viewer), [handle.as_str()]);
    assert!(handles(&list_changesets(&on_work_only, all()).await.unwrap()).is_empty());
}

/// Publishing from the other credential works, names the publisher, and
/// records its own audit entry.
#[tokio::test(flavor = "multi_thread")]
async fn the_other_credential_publishes_and_is_the_publisher() {
    use crate::store::audit::testing::entries;
    let world = world().await;
    let handle = draft(&world, &world.laptop, "b.md", FINE).await;

    let diff = pending_changes(&world.phone, pending(&handle))
        .await
        .unwrap();
    let published = publish(&world.phone, publish_params(&handle, false))
        .await
        .unwrap();

    assert_eq!(diff.files.len(), 1);
    assert_eq!(diff.files[0].path, "/b.md");
    // The opener's person, as before; the publisher is not the opener.
    assert!(diff.user.is_some());
    assert!(published.report.published);
    assert!(published.report.lint_overridden.is_empty());
    let (actor, user_id, message) = revision_of(&world, "b.md").await;
    assert_eq!(actor, "phone", "the revision names the publisher");
    assert_eq!(message, "Recovered");
    assert!(user_id.is_some());
    let recorded = entries(world.test.app.accounts().executor(), "catalog.published").await;
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].details["changeset"], handle.as_str());
    assert_eq!(state_of(&world, &handle).await.0, ChangesetState::Published);
    // The spent handle is refused by name, to the opener too.
    let again = publish(&world.laptop, publish_params(&handle, false))
        .await
        .unwrap_err();
    assert_eq!(again.kind(), "Refused");
}

/// By default lint errors refuse and the changeset stays open; a non-admin's
/// override is refused with nothing changed, whatever the handle; an admin's
/// override publishes and returns the findings.
#[tokio::test(flavor = "multi_thread")]
async fn the_lint_override_is_admin_only_and_waives_lint_only() {
    use crate::store::audit::testing::entries;
    let world = world().await;
    let handle = draft(&world, &world.laptop, "b.md", BROKEN).await;
    let made_up = "00000000-0000-4000-8000-000000000000";

    let refused = publish(&world.phone, publish_params(&handle, false))
        .await
        .unwrap_err();
    let non_admin = publish(&world.phone, publish_params(&handle, true))
        .await
        .unwrap_err();
    let opener = publish(&world.laptop, publish_params(&handle, true))
        .await
        .unwrap_err();
    let unknown = publish(&world.phone, publish_params(made_up, true))
        .await
        .unwrap_err();

    assert_eq!(refused.kind(), "LintFailed");
    for error in [&non_admin, &opener, &unknown] {
        assert_eq!(error.kind(), "Forbidden", "{error}");
    }
    let untouched = (ChangesetState::Open, vec!["b.md".to_string()]);
    assert_eq!(state_of(&world, &handle).await, untouched);
    assert!(!is_published(&world, "b.md").await);

    let overridden = publish(&world.carol, publish_params(&handle, true))
        .await
        .unwrap();

    assert!(overridden.report.published);
    assert!(
        overridden
            .report
            .lint_overridden
            .iter()
            .any(|finding| finding.rule == "broken-link"),
        "{:?}",
        overridden.report.lint_overridden
    );
    assert!(is_published(&world, "b.md").await);
    let (actor, _, _) = revision_of(&world, "b.md").await;
    assert_eq!(actor, "carol-key");
    let recorded = entries(world.test.app.accounts().executor(), "catalog.published").await;
    assert_eq!(recorded[0].details["lint_override"], true);
}

/// The override waives lint only: a conflict and a secret still refuse,
/// and the draft and the catalog stay as they were.
#[tokio::test(flavor = "multi_thread")]
async fn the_override_still_refuses_a_conflict_and_a_secret() {
    let world = world().await;
    // A conflict: a.md is edited by two changesets; the first publishes.
    let first = open(&world.laptop).await;
    let second = open(&world.laptop).await;
    for (handle, text) in [(&first, "First.\n"), (&second, "Second.\n")] {
        let params = ReplaceBodyParams {
            path: "/a.md".to_string(),
            body: text.to_string(),
            expected_revision: None,
            changeset: handle.clone(),
        };
        replace_body(&world.laptop, params)
            .await
            .expect("edit a.md");
    }
    publish(&world.laptop, publish_params(&first, false))
        .await
        .unwrap();
    let before = state_of(&world, &second).await;

    let conflict = publish(&world.carol, publish_params(&second, true))
        .await
        .unwrap_err();

    assert_eq!(conflict.kind(), "Conflict");
    assert_eq!(state_of(&world, &second).await, before);
    // A secret, stored directly (the write tools refuse it earlier).
    let leaky = draft(
        &world,
        &world.laptop,
        "leak.md",
        "---\ntype: Note\ntitle: L\ndescription: L.\n---\n# L\n\npassword = Ab1Ab1Ab1Ab1\n",
    )
    .await;

    let secret = publish(&world.carol, publish_params(&leaky, true))
        .await
        .unwrap_err();

    assert_eq!(secret.kind(), "SecretDetected");
    assert_eq!(
        state_of(&world, &leaky).await,
        (ChangesetState::Open, vec!["leak.md".to_string()])
    );
    assert!(!is_published(&world, "leak.md").await);
}

fn lint_of(handle: &str) -> LintParams {
    LintParams {
        catalog: None,
        changeset: Some(handle.to_string()),
    }
}

/// Issue #1350: the user's other credential lints the changeset and gets
/// the findings the opening key gets.
#[tokio::test(flavor = "multi_thread")]
async fn the_users_other_credential_lints_it_as_the_opener_does() {
    let world = world().await;
    let handle = draft(&world, &world.laptop, "b.md", BROKEN).await;

    let own = lint_report(&world.laptop, lint_of(&handle)).await.unwrap();
    let shared = lint_report(&world.phone, lint_of(&handle)).await.unwrap();

    assert!(own.pending);
    assert!(
        own.report
            .errors
            .iter()
            .any(|finding| finding.file == "b.md"),
        "the opener's lint reports the broken link: {own:?}"
    );
    assert_eq!(shared, own);
    // A read key of the user lints it too.
    let viewer = lint_report(&world.viewer, lint_of(&handle)).await.unwrap();
    assert_eq!(viewer, own);
    // Linting did not change the changeset.
    assert_eq!(
        state_of(&world, &handle).await,
        (ChangesetState::Open, vec!["b.md".to_string()])
    );
}

/// Everyone else, and a made-up handle, get the same `UnknownChangeset`
/// from `lint`: no existence oracle.
#[tokio::test(flavor = "multi_thread")]
async fn lint_refuses_everyone_else_as_for_a_made_up_handle() {
    let world = world().await;
    let handle = draft(&world, &world.laptop, "b.md", BROKEN).await;
    let made_up = "00000000-0000-4000-8000-000000000000";

    for (who, ctx) in [
        ("bob", &world.bob),
        ("work_only", &world.work_only),
        ("legacy", &world.legacy),
    ] {
        let refused = lint_report(ctx, lint_of(&handle)).await.unwrap_err();
        let fake = lint_report(ctx, lint_of(made_up)).await.unwrap_err();
        assert_eq!(refused.kind(), "UnknownChangeset", "{who}");
        assert_eq!(
            refused.to_string().replace(&handle, made_up),
            fake.to_string(),
            "{who}: the answer differs from a made-up handle's"
        );
    }
}

/// A closed changeset is refused to the other credential as it is to the
/// opener (it resolves, then is not open).
#[tokio::test(flavor = "multi_thread")]
async fn lint_of_a_published_changeset_is_refused() {
    let world = world().await;
    let handle = draft(&world, &world.laptop, "b.md", FINE).await;
    publish(&world.laptop, publish_params(&handle, false))
        .await
        .unwrap();

    let own = lint_report(&world.laptop, lint_of(&handle))
        .await
        .unwrap_err();
    let shared = lint_report(&world.phone, lint_of(&handle))
        .await
        .unwrap_err();

    assert_eq!(own.kind(), "Refused");
    assert_eq!(shared.to_string(), own.to_string());
}

/// Every read through a changeset resolves it for the user's credentials,
/// including a read key, and not for another user's.
#[tokio::test(flavor = "multi_thread")]
async fn every_read_through_a_changeset_follows_the_user_rule() {
    let world = world().await;
    let handle = draft(&world, &world.laptop, "b.md", FINE).await;
    let concept = |changeset: &str| GetConceptParams {
        at: None,
        revision: None,
        path: "/b.md".to_string(),
        catalog: None,
        links: false,
        raw: false,
        section: None,
        full: false,
        changeset: Some(changeset.to_string()),
    };
    let questions = |changeset: &str| CatalogParam {
        catalog: None,
        changeset: Some(changeset.to_string()),
    };

    for (who, ctx) in [
        ("laptop", &world.laptop),
        ("phone", &world.phone),
        ("viewer", &world.viewer),
    ] {
        let seen = get_concept(ctx, concept(&handle)).await.expect(who);
        assert_eq!(seen.path, "/b.md", "{who}");
        links(ctx, links_through(&handle)).await.expect(who);
        open_questions(ctx, questions(&handle)).await.expect(who);
    }
    let refused = get_concept(&world.bob, concept(&handle)).await.unwrap_err();
    let fake = get_concept(&world.bob, concept("00000000-0000-4000-8000-000000000000"))
        .await
        .unwrap_err();
    assert_eq!(refused.kind(), "UnknownChangeset");
    assert_eq!(
        refused
            .to_string()
            .replace(&handle, "00000000-0000-4000-8000-000000000000"),
        fake.to_string()
    );
    assert_eq!(
        links(&world.bob, links_through(&handle))
            .await
            .unwrap_err()
            .kind(),
        "UnknownChangeset"
    );
}
