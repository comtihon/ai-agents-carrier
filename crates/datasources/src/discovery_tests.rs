use std::sync::Arc;

use wiremock::ResponseTemplate;

use super::*;
use crate::credentials::SecretStorage;
use crate::sheets::{FileStatus, GoogleFiles};
use crate::testing::{api, client, credentials, ok, seen};

fn bearer() -> DataSourceAuth {
    serde_json::from_value(json!({"type": "bearer", "token": "sk-unit-test-probe"})).unwrap()
}

#[tokio::test]
async fn a_probe_tells_the_address_from_the_credential() {
    let server = api(|r| match (r.path.as_str(), r.headers.contains_key("authorization")) {
        ("/open", _) | ("/closed", true) => ok(json!({})),
        ("/missing", _) => ResponseTemplate::new(404),
        _ => ResponseTemplate::new(401),
    })
    .await;
    let credentials = credentials(SecretStorage::Plaintext);
    for (path, auth, url_status, auth_status, error) in [
        ("/open", DataSourceAuth::None, UrlStatus::Ok, AuthStatus::Skipped, None),
        ("/missing", DataSourceAuth::None, UrlStatus::Ok, AuthStatus::Skipped, None),
        (
            "/closed",
            DataSourceAuth::None,
            UrlStatus::Unauthorized,
            AuthStatus::Skipped,
            Some("Server requires authentication"),
        ),
        ("/closed", bearer(), UrlStatus::Ok, AuthStatus::Ok, None),
        ("/never", bearer(), UrlStatus::Unauthorized, AuthStatus::Failed, Some("Credentials rejected (401)")),
    ] {
        let url = format!("{}{path}", server.uri());
        let found = probe(&client(), &credentials, &url, SourceKind::Http, &auth).await;
        assert_eq!(
            (found.url_status, found.auth_status, found.error.as_deref()),
            (url_status, auth_status, error),
            "{path}"
        );
    }
    let gone = probe(&client(), &credentials, "http://127.0.0.1:9/", SourceKind::Http, &DataSourceAuth::None).await;
    assert_eq!(gone.url_status, UrlStatus::Unreachable);
}

#[tokio::test]
async fn a_redirect_to_another_origin_does_not_get_the_credential() {
    let other = api(|_| ok(json!({}))).await;
    let target = other.uri();
    let server = api(move |_| ResponseTemplate::new(302).insert_header("location", target.as_str())).await;
    probe(&client(), &credentials(SecretStorage::Plaintext), &server.uri(), SourceKind::Http, &bearer()).await;
    assert!(seen(&server).await[0].headers.contains_key("authorization"));
    assert!(!seen(&other).await[0].headers.contains_key("authorization"));
}

#[tokio::test]
async fn schemas_are_fetched_from_endpoints_and_files() {
    let server = api(|r| match (r.method.as_str(), r.path.as_str()) {
        ("GET", "/openapi.json") => ok(json!({"openapi": "3.0.0", "paths": {"/a": {"get": {"operationId": "listA"}}}})),
        ("GET", "/schema.graphql") => ResponseTemplate::new(200).set_body_string("type Query { users: [String] }"),
        ("GET", "/huge") => ResponseTemplate::new(200).set_body_bytes(vec![b' '; MAX_SPEC_BYTES + 1]),
        ("GET", "/private") => ResponseTemplate::new(403),
        _ => ResponseTemplate::new(404),
    })
    .await;
    let fetch = |path: &str, kind: SourceKind| {
        let url = format!("{}{path}", server.uri());
        async move {
            fetch_schema(&client(), &credentials(SecretStorage::Plaintext), &url, kind, &DataSourceAuth::None).await
        }
    };
    assert_eq!(fetch("/openapi.json", SourceKind::Http).await.unwrap().operations[0].name, "lista");
    assert_eq!(fetch("/schema.graphql", SourceKind::Graphql).await.unwrap().operations.len(), 1);
    for (path, expected) in [
        ("/huge", "larger than 8 MB"),
        ("/private", "Schema URL returned HTTP 403 (authentication required)"),
        ("/none", "Schema URL returned HTTP 404 (request failed)"),
    ] {
        let error = fetch(path, SourceKind::Http).await.unwrap_err().to_string();
        assert!(error.contains(expected), "{error}");
    }
}

#[tokio::test]
async fn a_drive_link_is_checked_as_the_service_account() {
    const SHEET: &str = "application/vnd.google-apps.spreadsheet";
    let server = api(|r| match r.path.as_str() {
        "/sheet" => ok(json!({"id": "sheet", "name": "Plan", "mimeType": SHEET, "capabilities": {"canEdit": true}})),
        "/pdf" => ok(json!({"id": "pdf", "name": "Scan", "mimeType": "application/pdf"})),
        _ => ResponseTemplate::new(404),
    })
    .await;
    let files =
        GoogleFiles::new(client(), Arc::new(credentials(SecretStorage::Plaintext))).with_endpoint(&server.uri());
    let link = |id: &str| format!("https://docs.google.com/spreadsheets/d/{id}/edit");
    let found = files.resolve(&link("sheet")).await;
    assert_eq!((found.status, found.name.as_deref(), found.can_edit), (FileStatus::Ok, Some("Plan"), Some(true)));
    assert_eq!(seen(&server).await[0].q("supportsAllDrives"), "true");
    assert_eq!(files.resolve(&link("pdf")).await.status, FileStatus::WrongType);
    let hidden = files.resolve(&link("hidden")).await;
    assert_eq!(hidden.status, FileStatus::NoAccess);
    assert!(hidden.error.unwrap().starts_with("sheets@unit.example cannot see that document yet"));
    assert_eq!(files.resolve("hello").await.status, FileStatus::Invalid);
}
