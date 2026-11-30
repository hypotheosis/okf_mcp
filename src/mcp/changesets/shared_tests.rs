//! The same-user recovery path and the admin lint override (issue #1344).
//!
//! A caller with `write` on a catalog may list, inspect (`pending_changes`)
//! and publish a changeset another credential of the same user opened; no
//! other operation, and no one else, reaches it. `publish` takes an
//! admin-only `override_lint` that waives lint errors and nothing else.

use super::*;

use chrono::Utc;

use crate::config::Config;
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

/// Alice's other credential resolves the handle for `pending_changes` and
/// `publish` (`changeset_shared`), and for nothing else.
#[tokio::test(flavor = "multi_thread")]
async fn the_users_other_credential_resolves_it_for_inspection_and_publish_only() {
    let world = world().await;
    let handle = draft(&world, &world.laptop, "b.md", FINE).await;

    let shared_read = world.phone.changeset_shared(&handle, Access::Read).await;
    let shared_write = world.phone.changeset_shared(&handle, Access::Write).await;
    let narrow = world.phone.changeset(&handle, Access::Write).await;
    let pinned = world.phone.pin(Some(&handle)).await;
    let discarded = discard(
        &world.phone,
        DiscardParams {
            paths: None,
            changeset: handle.clone(),
        },
    )
    .await;
    let written = replace_body(
        &world.phone,
        ReplaceBodyParams {
            path: "/b.md".to_string(),
            body: "Changed.\n".to_string(),
            changeset: handle.clone(),
        },
    )
    .await;
    let reverted = revert(
        &world.phone,
        RevertParams {
            path: "/a.md".to_string(),
            revision: 1,
            expected_revision: None,
            changeset: handle.clone(),
        },
    )
    .await;

    assert_eq!(shared_read.unwrap().row.handle, handle);
    assert_eq!(shared_write.unwrap().row.handle, handle);
    for (what, refused) in [
        ("changeset", narrow.map(drop)),
        ("pin", pinned.map(drop)),
        ("discard", discarded.map(drop)),
        ("write", written.map(drop)),
        ("revert", reverted.map(drop)),
    ] {
        let kind = refused.expect_err(what).kind();
        assert_eq!(kind, "UnknownChangeset", "{what}");
    }
    // None of the refusals touched it.
    assert_eq!(
        state_of(&world, &handle).await,
        (ChangesetState::Open, vec!["b.md".to_string()])
    );
}

/// Everyone else gets `UnknownChangeset`, indistinguishable from a
/// made-up handle: a read key of the same user, another user with write
/// access, a key outside the catalog, and a key no user owns.
#[tokio::test(flavor = "multi_thread")]
async fn nobody_else_resolves_it() {
    let world = world().await;
    let handle = draft(&world, &world.laptop, "b.md", FINE).await;
    let made_up = "00000000-0000-4000-8000-000000000000";

    for (who, ctx) in [
        ("viewer", &world.viewer),
        ("bob", &world.bob),
        ("work_only", &world.work_only),
        ("legacy", &world.legacy),
    ] {
        for access in [Access::Read, Access::Write] {
            let refused = ctx.changeset_shared(&handle, access).await.expect_err(who);
            let fake = ctx.changeset_shared(made_up, access).await.expect_err(who);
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

    let mine = world.legacy.changeset_shared(&own, Access::Write).await;
    let theirs = world.laptop.changeset_shared(&own, Access::Write).await;
    let listed = list_changesets(&world.legacy, all()).await.unwrap();
    let users = list_changesets(&world.laptop, all()).await.unwrap();

    assert!(mine.is_ok());
    assert_eq!(theirs.unwrap_err().kind(), "UnknownChangeset");
    assert_eq!(handles(&listed), [own.as_str()]);
    assert!(listed.changesets[0].own);
    assert!(handles(&users).is_empty());
}

/// The listing agrees with the boundary: the user's other credential sees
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
    assert!(handles(&by_viewer).is_empty());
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

/// A changeset whose `key_id` is a `session:<name>` id (none can be opened:
/// `open_changeset` refuses a console session) is matched to nobody by that
/// name: not to the user it names, and not to a user created later under the
/// same name after the first is deleted.
#[tokio::test(flavor = "multi_thread")]
async fn a_session_named_changeset_is_nobodys_even_after_the_name_is_reused() {
    use crate::store::audit::AuditActor;
    use crate::store::users::{self, DeleteOptions};
    let world = world().await;
    let accounts = world.test.app.accounts().executor();
    crate::db::another_user(accounts, "dana").await;
    let key = |name: &'static str| async {
        let secret = stored_secret_of(&world.test, "dana", name, Access::Write, BOTH, false).await;
        context(
            &world.test,
            cached_principal(&world.test, &secret).await,
            None,
        )
    };
    let first = key("dana-1").await;
    let second = key("dana-2").await;
    let handle = draft(&world, &first, "b.md", FINE).await;
    // The row as an old or foreign writer could have left it.
    sqlx::query("UPDATE catalog.changesets SET key_id = 'session:dana' WHERE handle = $1")
        .bind(&handle)
        .execute(&crate::db::store_pool(accounts))
        .await
        .expect("name the opener by session");

    let before = second.changeset_shared(&handle, Access::Write).await;
    let listed_before = list_changesets(&second, all()).await.unwrap();
    users::delete(
        accounts,
        "dana",
        DeleteOptions::default(),
        &AuditActor::cli(),
        Utc::now(),
    )
    .await
    .expect("delete the user");
    crate::db::another_user(accounts, "dana").await;
    let reborn = key("dana-3").await;
    let after = reborn.changeset_shared(&handle, Access::Write).await;
    let inspected = pending_changes(&reborn, pending(&handle)).await;
    let published = publish(&reborn, publish_params(&handle, false)).await;
    let listed_after = list_changesets(&reborn, all()).await.unwrap();

    assert_eq!(before.unwrap_err().kind(), "UnknownChangeset");
    assert!(handles(&listed_before).is_empty());
    assert_eq!(after.unwrap_err().kind(), "UnknownChangeset");
    assert_eq!(inspected.unwrap_err().kind(), "UnknownChangeset");
    assert_eq!(published.unwrap_err().kind(), "UnknownChangeset");
    assert!(handles(&listed_after).is_empty());
    assert!(!is_published(&world, "b.md").await);
}

/// The shared listing honours the connection's catalog selection: a
/// changeset of the same user in a catalog the connection leaves out is not
/// listed, and neither is it resolvable from that connection.
#[tokio::test(flavor = "multi_thread")]
async fn the_shared_listing_leaves_out_catalogs_outside_the_connection() {
    let world = world().await;
    let handle = draft(&world, &world.laptop, "b.md", FINE).await;
    let secret = stored_secret_of(
        &world.test,
        crate::db::TEST_USER,
        "work-conn",
        Access::Write,
        BOTH,
        false,
    )
    .await;
    let principal = cached_principal(&world.test, &secret).await;
    let on_work = context(&world.test, principal.clone(), Some(&["work"]));
    let on_both = context(&world.test, principal, None);

    let hidden = list_changesets(&on_work, all()).await.unwrap();
    let hidden_named = list_changesets(
        &on_work,
        ListParams {
            catalog: Some("pg".to_string()),
        },
    )
    .await;
    let shown = list_changesets(&on_both, all()).await.unwrap();
    let resolved = on_work.changeset_shared(&handle, Access::Write).await;

    assert!(handles(&hidden).is_empty());
    assert!(hidden_named.map_or(true, |listed| handles(&listed).is_empty()));
    assert_eq!(handles(&shown), [handle.as_str()]);
    assert_eq!(resolved.unwrap_err().kind(), "UnknownChangeset");
}
