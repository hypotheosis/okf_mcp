//! `PUT /api/v1/catalogs/{catalog}/attachment-quota` (attachments plan Task 9,
//! issue #1377): admin only, audited as `catalog.quota_changed`.

use axum::http::StatusCode;
use serde_json::json;

use crate::http::api::testing::{app, assert_matrix, every_catalog_admin, send, Row};
use crate::mcp::testing::TestApp;

const URI: &str = "/api/v1/catalogs/main/attachment-quota";

/// The catalog's stored override.
async fn stored(test: &TestApp) -> Option<i64> {
    sqlx::query_scalar("SELECT attachment_quota FROM catalogs WHERE name = 'main'")
        .fetch_one(test.app.accounts().executor())
        .await
        .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn only_an_every_catalog_admin_may_set_a_quota() {
    let test = app().await;

    // A key that reaches the catalog, even an admin one, is refused; so is a
    // read or write key, and a key of another catalog.
    assert_matrix(
        &test,
        &[Row {
            method: "PUT",
            uri: URI.to_string(),
            body: Some(json!({"bytes": 1_000_000})),
            read: 403,
            write: 403,
            admin: 403,
            stranger: 403,
        }],
    )
    .await;

    assert_eq!(stored(&test).await, None, "nothing changed");
    let entries: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_entries WHERE action = 'catalog.quota_changed'",
    )
    .fetch_one(test.app.accounts().executor())
    .await
    .unwrap();
    assert_eq!(entries, 0, "a refused request is not audited as a change");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_admin_sets_and_clears_a_quota_and_each_change_is_audited() {
    let test = app().await;
    let root = every_catalog_admin(&test).await;

    let (status, set) = send(
        &test,
        "PUT",
        URI,
        Some(&root),
        Some(json!({"bytes": 5_000_000})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{set}");
    assert_eq!(
        set,
        json!({"name": "main", "previous": null, "bytes": 5_000_000})
    );
    assert_eq!(stored(&test).await, Some(5_000_000));
    // The same value again changes and records nothing.
    let (again, _) = send(
        &test,
        "PUT",
        URI,
        Some(&root),
        Some(json!({"bytes": 5_000_000})),
    )
    .await;
    assert_eq!(again, StatusCode::OK);
    let (cleared, body) = send(&test, "PUT", URI, Some(&root), Some(json!({"bytes": null}))).await;
    assert_eq!(cleared, StatusCode::OK, "{body}");
    assert_eq!(
        body,
        json!({"name": "main", "previous": 5_000_000, "bytes": null})
    );
    assert_eq!(stored(&test).await, None);

    let details: Vec<serde_json::Value> = sqlx::query_scalar(
        "SELECT details FROM audit_entries WHERE action = 'catalog.quota_changed' \
         AND target_name = 'main' ORDER BY id",
    )
    .fetch_all(test.app.accounts().executor())
    .await
    .unwrap();
    assert_eq!(
        details,
        [
            json!({"from": null, "to": 5_000_000}),
            json!({"from": 5_000_000, "to": null})
        ]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_quota_request_must_be_well_formed_and_name_a_catalog() {
    let test = app().await;
    let root = every_catalog_admin(&test).await;

    let (missing, _) = send(&test, "PUT", URI, Some(&root), Some(json!({}))).await;
    let (negative, _) = send(&test, "PUT", URI, Some(&root), Some(json!({"bytes": -1}))).await;
    let (unknown, _) = send(
        &test,
        "PUT",
        "/api/v1/catalogs/nowhere/attachment-quota",
        Some(&root),
        Some(json!({"bytes": 1})),
    )
    .await;
    let (too_big, _) = send(
        &test,
        "PUT",
        URI,
        Some(&root),
        Some(json!({"bytes": u64::MAX})),
    )
    .await;

    assert_eq!(missing, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(negative, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(unknown, StatusCode::NOT_FOUND);
    assert_eq!(too_big, StatusCode::CONFLICT);
    assert_eq!(stored(&test).await, None);
}
