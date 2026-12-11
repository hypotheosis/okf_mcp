//! Tests of remembered consent: the client fingerprint and the clean-up.
use chrono::TimeDelta;

use super::*;
use crate::db::test_db;
use crate::store::oauth::clients::ClientKind;

fn client() -> ClientRecord {
    ClientRecord {
        client_id: "https://cimd.example.com/client.json".to_string(),
        kind: ClientKind::Cimd,
        client_name: Some("Example Client".to_string()),
        redirect_uris: vec![
            "https://client.example.com/b".to_string(),
            "https://client.example.com/a".to_string(),
        ],
        metadata: serde_json::json!({"b": {"y": 1, "x": 2}, "a": [3, 1]}),
        fetched_at: None,
        cache_expires_at: None,
        created_at: Utc::now(),
    }
}

#[test]
fn the_fingerprint_ignores_fetch_times_and_key_and_uri_order() {
    let base = client();
    let mut other = client();
    other.fetched_at = Some(Utc::now());
    other.created_at = Utc::now() - TimeDelta::days(3);
    other.redirect_uris.reverse();
    other.metadata = serde_json::json!({"a": [3, 1], "b": {"x": 2, "y": 1}});

    assert_eq!(Fingerprint::of(&base), Fingerprint::of(&other));
}

#[test]
fn the_fingerprint_changes_with_the_identity() {
    let base = Fingerprint::of(&client());
    let mut renamed = client();
    renamed.client_name = Some("Another".to_string());
    let mut unnamed = client();
    unnamed.client_name = None;
    let mut moved = client();
    moved
        .redirect_uris
        .push("https://client.example.com/c".to_string());
    let mut other_metadata = client();
    other_metadata.metadata = serde_json::json!({"b": {"y": 1, "x": 3}, "a": [3, 1]});
    let mut reordered_array = client();
    reordered_array.metadata = serde_json::json!({"b": {"y": 1, "x": 2}, "a": [1, 3]});
    let mut other_kind = client();
    other_kind.kind = ClientKind::Dcr;
    let mut other_id = client();
    other_id.client_id = "https://cimd.example.com/other.json".to_string();

    for changed in [
        renamed,
        unnamed,
        moved,
        other_metadata,
        reordered_array,
        other_kind,
        other_id,
    ] {
        assert_ne!(base, Fingerprint::of(&changed));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn prune_deletes_only_idle_consents() {
    let db = test_db().await;
    let user = crate::store::users::tests::seed_user(&db.pool, "alice", None).await;
    let record = crate::store::oauth::codes::insert_test_client(
        &db.pool,
        "https://cimd.example.com/client.json",
        ClientKind::Cimd,
        "https://client.example.com/callback",
    )
    .await;
    let fingerprint = Fingerprint::of(&record);
    sqlx::query("INSERT INTO oauth_consents (user_id, client_id, fingerprint, catalogs, created_at, last_used_at) VALUES ($1, $2, $3, 1, now(), now() - interval '40 days')")
        .bind(&user.id)
        .bind(&record.client_id)
        .bind(fingerprint.as_slice())
        .execute(&db.pool)
        .await
        .unwrap();

    let kept = prune(&db.pool, Utc::now() - TimeDelta::days(60))
        .await
        .unwrap();
    let removed = prune(&db.pool, Utc::now() - TimeDelta::days(30))
        .await
        .unwrap();

    assert_eq!((kept, removed), (0, 1));
}
