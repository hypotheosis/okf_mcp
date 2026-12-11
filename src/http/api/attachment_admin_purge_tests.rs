//! `POST /api/v1/attachments/purge` and `GET .../purge/{id}` (plan Task 15,
//! issue #1383): who may call them, what they answer, and that every refusal
//! wrote nothing.

use axum::http::StatusCode;
use chrono::Utc;
use serde_json::json;

use crate::attachments::admin_purge_tests::{
    account_count, digest_of, everything, is_live, manifest_in, world, World, OTHER, PIC,
};
use crate::attachments::manifest::Manifest;
use crate::http::api::testing::send;
use crate::mcp::testing::stored_secret_of;
use crate::store::audit::AuditActor;
use crate::store::keys::{self, Access, Grants, NewKey, NewProvisioner};

const URI: &str = "/api/v1/attachments/purge";

/// A key `name` of `user` at `access` reaching every catalog.
async fn every_catalog_key(w: &World, user: &str, name: &str, access: Access) -> String {
    let new = NewKey {
        name,
        access,
        maintenance_report: false,
        grants: Grants::All,
        default_catalog: None,
        actor: name,
        user,
        self_issued: false,
        expires_at: None,
        levels: &[],
    };
    keys::create_with_id(
        w.fx.test.app.accounts().executor(),
        &new,
        &AuditActor::cli(),
        Utc::now(),
    )
    .await
    .expect("create the key")
    .key
}

/// The digest body for `PIC`.
fn pic_body(reason: &str) -> serde_json::Value {
    json!({"reason": reason, "sha256": digest_of(PIC).to_string()})
}

#[tokio::test(flavor = "multi_thread")]
async fn an_admin_users_every_catalog_key_purges_and_reads_the_progress() {
    let w = world().await;

    let (status, body) = send(
        &w.fx.test,
        "POST",
        URI,
        Some(&w.staff_key),
        Some(pic_body("court order 7")),
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["completed"], true);
    assert_eq!(body["catalog_count"], 3);
    assert_eq!(body["targets"], 3);
    for name in ["pg", "pg2", "far"] {
        assert!(matches!(
            manifest_in(&w, name).await,
            Manifest::Purged { .. }
        ));
    }
    let id = body["id"].as_str().expect("the request id");
    let (status, progress) = send(
        &w.fx.test,
        "GET",
        &format!("{URI}/{id}"),
        Some(&w.staff_key),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{progress}");
    assert_eq!(progress["completed"], true);
    assert_eq!(progress["notified"], 3);
    let (status, _) = send(
        &w.fx.test,
        "GET",
        &format!("{URI}/{}", uuid::Uuid::new_v4()),
        Some(&w.staff_key),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_path_body_purges_one_catalog() {
    let w = world().await;
    let (status, body) = send(
        &w.fx.test,
        "POST",
        URI,
        Some(&w.staff_key),
        Some(json!({"reason": "court order 8", "catalog": "pg", "path": "/a.files/pic.txt"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["catalog_count"], 1);
    assert!(matches!(
        manifest_in(&w, "pg").await,
        Manifest::Purged { .. }
    ));
    assert!(is_live(&manifest_in(&w, "pg2").await));
}

#[tokio::test(flavor = "multi_thread")]
async fn every_caller_who_may_not_purge_is_refused_and_nothing_is_written() {
    let w = world().await;
    let test = &w.fx.test;
    let alice = crate::db::TEST_USER;
    let provisioner = keys::create_provisioner(
        test.app.accounts().executor(),
        &NewProvisioner {
            name: "signup",
            actor: "signup",
            user: "staff",
        },
        &AuditActor::cli(),
        Utc::now(),
    )
    .await
    .expect("a provisioner")
    .key;
    let callers: Vec<(&str, Option<String>, StatusCode)> = vec![
        ("no credential", None, StatusCode::UNAUTHORIZED),
        (
            "a read key",
            Some(every_catalog_key(&w, "staff", "staff-read", Access::Read).await),
            StatusCode::FORBIDDEN,
        ),
        (
            "a write key",
            Some(every_catalog_key(&w, "staff", "staff-write", Access::Write).await),
            StatusCode::FORBIDDEN,
        ),
        (
            "an admin key of a user who is not an admin user",
            Some(every_catalog_key(&w, alice, "alice-admin", Access::Admin).await),
            StatusCode::FORBIDDEN,
        ),
        (
            "an admin key scoped to named catalogs",
            Some(
                stored_secret_of(test, "staff", "staff-scoped", Access::Admin, &["pg"], false)
                    .await,
            ),
            StatusCode::FORBIDDEN,
        ),
        ("a provisioner", Some(provisioner), StatusCode::FORBIDDEN),
    ];
    let before = everything(&w).await;

    for (who, key, want) in &callers {
        let (status, body) = send(test, "POST", URI, key.as_deref(), Some(pic_body("r"))).await;
        assert_eq!(status, *want, "{who}: {body}");
        let (status, _) = send(
            test,
            "GET",
            &format!("{URI}/{}", uuid::Uuid::new_v4()),
            key.as_deref(),
            None,
        )
        .await;
        assert_eq!(status, *want, "{who} (status)");
    }

    assert_eq!(everything(&w).await, before);
    // The provisioner gate records its refusals itself (one entry per route and
    // hour, written as the request ends, so a read straight after may not see
    // the last); the purge wrote nothing else, which `everything` shows.
    let refused = crate::store::audit::testing::entries(
        w.fx.test.app.accounts().executor(),
        "provisioner.refused",
    )
    .await;
    assert!(refused.len() <= 2, "{refused:?}");
    assert_eq!(
        account_count(&w, "SELECT count(*) FROM attachment_admin_purges").await,
        0
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_demoted_admin_users_key_is_refused_and_nothing_is_written() {
    let w = world().await;
    crate::store::users::set_admin(
        w.fx.test.app.accounts().executor(),
        "staff",
        crate::store::users::AdminChange {
            on: false,
            allow_last: true,
        },
        &AuditActor::cli(),
        Utc::now(),
    )
    .await
    .expect("demote");
    let before = everything(&w).await;

    let (status, body) = send(
        &w.fx.test,
        "POST",
        URI,
        Some(&w.staff_key),
        Some(pic_body("r")),
    )
    .await;

    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let after = everything(&w).await;
    // The demotion's own audit entry predates `before`.
    assert_eq!(after, before);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_bad_body_is_refused_and_writes_nothing() {
    let w = world().await;
    let before = everything(&w).await;
    let digest = digest_of(PIC).to_string();
    let other = digest_of(OTHER).to_string();
    let bodies = [
        (json!({"sha256": digest}), StatusCode::UNPROCESSABLE_ENTITY),
        (
            json!({"reason": "", "sha256": digest}),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            json!({"reason": "r", "sha256": "ABC"}),
            StatusCode::BAD_REQUEST,
        ),
        (json!({"reason": "r"}), StatusCode::BAD_REQUEST),
        (
            json!({"reason": "r", "sha256": other, "catalog": "pg", "path": "/a.files/pic.txt"}),
            StatusCode::BAD_REQUEST,
        ),
        (
            json!({"reason": "r", "sha256": digest, "extra": 1}),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            json!({"reason": "r", "catalog": "pg", "path": "/a.files/none.txt"}),
            StatusCode::NOT_FOUND,
        ),
    ];
    for (body, want) in bodies {
        let (status, reply) = send(
            &w.fx.test,
            "POST",
            URI,
            Some(&w.staff_key),
            Some(body.clone()),
        )
        .await;
        assert_eq!(status, want, "{body}: {reply}");
    }
    assert_eq!(everything(&w).await, before);
}

/// A body naming neither form, or both, is a malformed request (issue #1503):
/// 400 with the `InvalidPath` error shape that names the `body` field.
#[tokio::test(flavor = "multi_thread")]
async fn a_body_naming_neither_or_both_forms_is_a_400_naming_the_body() {
    let w = world().await;
    let digest = digest_of(PIC).to_string();
    let bodies = [
        json!({"reason": "r"}),
        json!({"reason": "r", "sha256": digest, "catalog": "pg", "path": "/a.files/pic.txt"}),
    ];
    for body in bodies {
        let (status, reply) = send(&w.fx.test, "POST", URI, Some(&w.staff_key), Some(body)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{reply}");
        assert_eq!(reply["error"], "InvalidPath", "{reply}");
        assert_eq!(reply["path"], "/body", "{reply}");
    }
}

/// With `[attachments]` disabled the routes answer 404 to staff and write
/// nothing: behaviour is unchanged for a server that does not use attachments.
#[tokio::test(flavor = "multi_thread")]
async fn a_disabled_server_answers_404_and_writes_nothing() {
    let fx =
        crate::attachments::testing::fixture(|config| config.attachments.enabled = false).await;
    let staff_key = crate::mcp::testing::staff_root(&fx.test).await;
    crate::store::users::set_admin(
        fx.test.app.accounts().executor(),
        "staff",
        crate::store::users::AdminChange {
            on: true,
            allow_last: false,
        },
        &AuditActor::cli(),
        Utc::now(),
    )
    .await
    .expect("make staff an admin user");

    let (status, body) = send(
        &fx.test,
        "POST",
        URI,
        Some(&staff_key),
        Some(pic_body("court order 9")),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let (status, body) = send(
        &fx.test,
        "GET",
        &format!("{URI}/{}", uuid::Uuid::new_v4()),
        Some(&staff_key),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let requests: i64 = sqlx::query_scalar("SELECT count(*) FROM attachment_admin_purges")
        .fetch_one(fx.test.app.accounts().executor())
        .await
        .unwrap();
    assert_eq!(requests, 0);
}
