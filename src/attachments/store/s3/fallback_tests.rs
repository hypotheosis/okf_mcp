//! Deleting on a service without `ListObjectVersions` (issue #1710), against a small fake
//! S3 service on a loopback port, so these run without a real server.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};

use axum::extract::State;
use axum::http::{Method, StatusCode, Uri};
use chrono::Utc;
use uuid::Uuid;

use super::*;
use crate::attachments::buckets::{BucketName, DownloadMode};
use crate::stores::LazySdk;

/// What the fake service holds, how it answers, and what it was asked.
#[derive(Default)]
struct Service {
    /// Key to last-modified time (RFC 3339).
    objects: BTreeMap<String, String>,
    /// The error `ListObjectVersions` answers with: status and code.
    versions_error: Option<(u16, &'static str)>,
    /// `GetBucketVersioning`: a status or none, or an error.
    versioning: Option<&'static str>,
    versioning_error: Option<(u16, &'static str)>,
    /// How many keys one `ListObjectsV2` page holds.
    page_size: usize,
    /// Truncated pages carry no continuation token.
    no_token: bool,
    /// `DeleteObjects` answers a per-object error and deletes nothing.
    delete_error: bool,
    /// The operations asked for, in order.
    calls: Vec<&'static str>,
}

type Shared = Arc<Mutex<Service>>;

fn lock(service: &Shared) -> MutexGuard<'_, Service> {
    service.lock().expect("no test panics holding the lock")
}

fn error(status: u16, code: &str) -> (StatusCode, String) {
    (
        StatusCode::from_u16(status).expect("a status"),
        format!("<Error><Code>{code}</Code><Message>no</Message></Error>"),
    )
}

/// The text between every `<tag>` and `</tag>` of `xml`.
fn tagged<'a>(xml: &'a str, tag: &str) -> Vec<&'a str> {
    let (open, close) = (format!("<{tag}>"), format!("</{tag}>"));
    xml.split(&open)
        .skip(1)
        .filter_map(|rest| rest.split(&close).next())
        .collect()
}

async fn answer(
    State(service): State<Shared>,
    method: Method,
    uri: Uri,
    body: String,
) -> (StatusCode, String) {
    let query: BTreeMap<String, String> =
        url::form_urlencoded::parse(uri.query().unwrap_or_default().as_bytes())
            .into_owned()
            .collect();
    let mut service = lock(&service);
    let ok = |text: String| (StatusCode::OK, text);
    if query.contains_key("versions") {
        service.calls.push("ListObjectVersions");
        let (status, code) = service.versions_error.unwrap_or((501, "NotImplemented"));
        error(status, code)
    } else if query.contains_key("versioning") {
        service.calls.push("GetBucketVersioning");
        if let Some((status, code)) = service.versioning_error {
            return error(status, code);
        }
        let status = service
            .versioning
            .map(|status| format!("<Status>{status}</Status>"))
            .unwrap_or_default();
        ok(format!(
            "<VersioningConfiguration>{status}</VersioningConfiguration>"
        ))
    } else if query.contains_key("uploads") {
        service.calls.push("ListMultipartUploads");
        ok(
            "<ListMultipartUploadsResult><IsTruncated>false</IsTruncated>\
            </ListMultipartUploadsResult>"
                .to_string(),
        )
    } else if query.get("list-type").map(String::as_str) == Some("2") {
        service.calls.push("ListObjectsV2");
        let prefix = query.get("prefix").cloned().unwrap_or_default();
        // The token is the last key of the page before: a place in key order.
        let after = query.get("continuation-token").cloned().unwrap_or_default();
        let mut keys = service
            .objects
            .iter()
            .filter(|(key, _)| key.starts_with(&prefix) && **key > after);
        let page: Vec<_> = keys.by_ref().take(service.page_size.max(1)).collect();
        let truncated = keys.next().is_some();
        let contents: String = page
            .iter()
            .map(|(key, when)| {
                format!("<Contents><Key>{key}</Key><LastModified>{when}</LastModified></Contents>")
            })
            .collect();
        let token = page
            .last()
            .filter(|_| truncated && !service.no_token)
            .map(|(key, _)| format!("<NextContinuationToken>{key}</NextContinuationToken>"))
            .unwrap_or_default();
        ok(format!(
            "<ListBucketResult><IsTruncated>{truncated}</IsTruncated>{contents}{token}\
             </ListBucketResult>"
        ))
    } else if method == Method::POST && query.contains_key("delete") {
        service.calls.push("DeleteObjects");
        assert!(!body.contains("<VersionId>"), "a version id in: {body}");
        if service.delete_error {
            return ok(
                "<DeleteResult><Error><Key>k</Key><Code>AccessDenied</Code></Error>\
                       </DeleteResult>"
                    .to_string(),
            );
        }
        for key in tagged(&body, "Key") {
            service.objects.remove(key);
        }
        ok("<DeleteResult></DeleteResult>".to_string())
    } else {
        error(400, "UnexpectedRequest")
    }
}

/// Serves `service` and returns a store on it.
async fn serve(service: Service) -> (S3Store, Shared) {
    let shared = Arc::new(Mutex::new(service));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("binds");
    let address = listener.local_addr().expect("an address");
    let router = axum::Router::new()
        .fallback(answer)
        .with_state(Arc::clone(&shared));
    // The server ends with the test's runtime.
    tokio::spawn(async move { axum::serve(listener, router).await });
    let access = AwsAccess::new(
        Arc::new(|name| name.starts_with("FAKE_").then(|| "fake-value".to_string())),
        crate::stores::aws_secret_reader(Arc::new(LazySdk::default())),
        Arc::new(LazySdk::default()),
    );
    let row = BucketRow {
        name: BucketName::default_bucket(),
        backend: BucketBackend::S3,
        bucket: Some("test-bucket".to_string()),
        region: Some("us-east-1".to_string()),
        endpoint: Some(format!("http://{address}").parse().expect("url")),
        public_endpoint: None,
        force_path_style: true,
        root: None,
        download: DownloadMode::Proxy,
        prefix: "files".to_string(),
        credential: "env:FAKE".to_string(),
    };
    let store = S3Store::new(&row, &access).await.expect("builds");
    (store, shared)
}

fn holding(keys: &[String]) -> Service {
    Service {
        objects: keys
            .iter()
            .map(|key| (key.clone(), "2020-01-01T00:00:00.000Z".to_string()))
            .collect(),
        page_size: 1,
        ..Service::default()
    }
}

fn keys(service: &Shared) -> Vec<String> {
    lock(service).objects.keys().cloned().collect()
}

#[tokio::test]
async fn the_object_and_its_temporary_copy_are_deleted_and_others_stay() {
    let digest = Digest::from_bytes([0xab; 32]);
    let content = ObjectKey::blob("files", 1, &digest);
    let tmp = ObjectKey::tmp("files", Uuid::nil());
    // The content key is a prefix of this one, so its listing names both.
    let neighbour = format!("{}0", content.as_str());
    let other = ObjectKey::tmp("files", Uuid::from_u128(1)).to_string();
    let (store, service) = serve(holding(&[
        content.to_string(),
        tmp.to_string(),
        neighbour.clone(),
        other.clone(),
    ]))
    .await;
    store.delete_all_versions(&content).await.expect("deletes");
    store.delete_all_versions(&tmp).await.expect("deletes");
    assert_eq!(keys(&service), [neighbour, other]);
    // Deleting what is absent succeeds, and sends no empty delete.
    let before = lock(&service).calls.len();
    store.delete_all_versions(&content).await.expect("deletes");
    assert!(!lock(&service).calls[before..].contains(&"DeleteObjects"));
}

#[tokio::test]
async fn a_sweep_deletes_old_objects_on_every_page_and_keeps_young_ones() {
    let tmp: Vec<String> = (0..7)
        .map(|n| ObjectKey::tmp("files", Uuid::from_u128(n)).to_string())
        .collect();
    let mut service = holding(&tmp);
    service.page_size = 2;
    // The first and fifth are younger than the cutoff.
    for young in [&tmp[0], &tmp[4]] {
        service
            .objects
            .insert(young.clone(), "2999-01-01T00:00:00.000Z".to_string());
    }
    let (store, service) = serve(service).await;
    let swept = tokio::time::timeout(Duration::from_secs(30), store.sweep_tmp(Utc::now()))
        .await
        .expect("the sweep ends")
        .expect("sweeps");
    assert_eq!(swept.versions_deleted, 5);
    assert_eq!(keys(&service), [tmp[0].clone(), tmp[4].clone()]);
}

#[tokio::test]
async fn only_not_implemented_falls_back() {
    let key = ObjectKey::tmp("files", Uuid::nil());
    for refusal in [(403, "AccessDenied"), (501, "SomethingElse")] {
        let mut service = holding(&[key.to_string()]);
        service.versions_error = Some(refusal);
        let (store, service) = serve(service).await;
        let failed = store.delete_all_versions(&key).await.expect_err("refused");
        assert!(failed.to_string().contains(refusal.1), "{failed}");
        assert_eq!(keys(&service), [key.to_string()]);
        assert_eq!(lock(&service).calls, ["ListObjectVersions"]);
    }
}

#[tokio::test]
async fn a_bucket_not_shown_to_be_unversioned_is_refused() {
    let key = ObjectKey::tmp("files", Uuid::nil());
    let cases = [
        (Some("Enabled"), None),
        (Some("Suspended"), None),
        (None, Some((501, "NotImplemented"))),
        (None, Some((403, "AccessDenied"))),
    ];
    for (versioning, versioning_error) in cases {
        let mut service = holding(&[key.to_string()]);
        service.versioning = versioning;
        service.versioning_error = versioning_error;
        let (store, service) = serve(service).await;
        let failed = store.delete_all_versions(&key).await;
        assert!(
            matches!(failed, Err(AttachmentError::Unavailable(_))),
            "{versioning:?} {versioning_error:?}: {failed:?}"
        );
        assert_eq!(keys(&service), [key.to_string()]);
        assert_eq!(
            lock(&service).calls,
            ["ListObjectVersions", "GetBucketVersioning"]
        );
    }
}

#[tokio::test]
async fn a_failed_or_unfinishable_delete_is_an_error() {
    let key = ObjectKey::tmp("files", Uuid::nil());
    let mut service = holding(&[key.to_string()]);
    service.delete_error = true;
    let (store, _) = serve(service).await;
    let failed = store.delete_all_versions(&key).await.expect_err("fails");
    assert!(failed.to_string().contains("AccessDenied"), "{failed}");

    // A truncated page with no token: the rest of the listing cannot be reached.
    let longer = format!("{}0", key.as_str());
    let mut service = holding(&[key.to_string(), longer]);
    service.no_token = true;
    let (store, _) = serve(service).await;
    let failed = store.delete_all_versions(&key).await.expect_err("fails");
    assert!(
        failed.to_string().contains("continuation token"),
        "{failed}"
    );
}
