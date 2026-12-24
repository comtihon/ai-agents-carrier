use carrier_net::test_keys::rsa;
use url::Url;

use super::*;
use crate::github::fixture::{Hub, KEY_VERSION, SECOND};
use crate::github::manifest::ManifestRequest;
use crate::github::GitHubDeployment;

const BASE: &str = "https://carrier.example.com";
const NEW: &str = "workflows";

fn urls() -> CarrierUrls {
    CarrierUrls {
        base: BASE.into(),
        events: format!("{BASE}/events"),
        setup: format!("{BASE}/setup"),
        manifest_callback: format!("{BASE}/callback"),
    }
}

fn message<T: std::fmt::Debug>(result: Result<T>) -> String {
    result.unwrap_err().to_string()
}

fn by_kms(app_id: &str) -> AppRequest {
    AppRequest { app_id: Some(app_id.into()), kms_key_version: Some(KEY_VERSION.into()), private_key: None }
}

fn asks(permissions: &[(&str, &str)]) -> AppManifestRequest {
    let permissions = permissions.iter().map(|(name, level)| ((*name).into(), (*level).into())).collect();
    AppManifestRequest { app_name: "acme workflows".into(), organization: Some("acme".into()), permissions }
}

fn state_of(started: &ManifestStart) -> String {
    let url = Url::parse(&started.post_url).unwrap();
    let state = url.query_pairs().find(|(name, _)| name == "state").unwrap().1.into_owned();
    state
}

async fn start(hub: &Hub, name: &str) -> Result<ManifestStart> {
    let request = asks(&[("contents", "write"), ("workflows", "write")]);
    hub.github.start_app_manifest(name, &request, &urls(), Some("root@example.com")).await
}

/// GitHub's answer for the code `good-code`, without a webhook secret.
fn created(hub: &Hub) {
    let app = json!({"id": 55, "slug": "acme-workflows", "client_id": "Iv1.m", "client_secret": "unit-test-client",
        "webhook_secret": null, "pem": rsa().pem});
    hub.api.on("POST /app-manifests/good-code/conversions", 201, app);
}

#[tokio::test]
async fn an_app_can_be_added_changed_and_removed() {
    let hub = Hub::start().await;
    assert!(hub.github.app_names().await.unwrap().is_empty());
    hub.github.save_app(NEW, &by_kms("55"), Some("root@example.com")).await.unwrap();
    let app = json!({"slug": "acme-workflows", "permissions": {"contents": "write", "workflows": "write"}});
    hub.api.on("GET /app", 200, app);
    let view = json!(hub.github.test_app(NEW).await.unwrap());
    assert_eq!((&view["name"], &view["source"], &view["app_id"]), (&json!(NEW), &json!("ui"), &json!("55")));
    assert_eq!((&view["app_slug"], &view["status"]), (&json!("acme-workflows"), &json!("ok")));
    assert_eq!(view["permissions"], json!({"contents": "write", "workflows": "write"}));
    let installed = json!({"account": "acme", "repository_selection": "selected", "suspended": false});
    assert_eq!(view["installations"], json!([installed]));
    let install = format!("{}/apps/acme-workflows/installations/new", hub.api.url());
    assert_eq!((&view["install_url"], &view["updated_by"]), (&json!(install), &json!("root@example.com")));

    // A key typed in is kept as ciphertext and never shown.
    let key = AppRequest { private_key: Some(SecretInput::typed(rsa().pem.clone())), ..AppRequest::default() };
    hub.github.save_app(NEW, &key, None).await.unwrap();
    let all = json!(hub.github.describe_apps().await.unwrap()).to_string();
    let stored = json!(hub.settings.0.lock().unwrap().values().collect::<Vec<_>>()).to_string();
    assert!(!all.contains("PRIVATE KEY") && !stored.contains("PRIVATE KEY"));
    assert_eq!(hub.github.app_names().await.unwrap(), [NEW]);

    hub.github.delete_app(NEW).await.unwrap();
    assert!(matches!(hub.github.delete_app(NEW).await, Err(Error::NotFound(_))));
    assert!(hub.github.config().await.unwrap().is_some(), "the main App stays");
}

#[tokio::test]
async fn a_stored_app_overrides_the_deployments_until_it_is_removed() {
    let hub = Hub::with_second_app().await;
    let shown = || async { json!(hub.github.describe_app(SECOND).await.unwrap()) };
    assert_eq!((&shown().await["source"], &shown().await["app_id"]), (&json!("env"), &json!("99")));
    hub.github.save_app(SECOND, &by_kms("55"), None).await.unwrap();
    assert_eq!((&shown().await["source"], &shown().await["app_id"]), (&json!("ui"), &json!("55")));
    // One that cannot be used is an error, not a reason to take the other.
    hub.settings.0.lock().unwrap().get_mut(&format!("{STORED}{SECOND}")).unwrap().fields["api_url"] = json!("ftp://x");
    hub.github.app(SECOND).invalidate().await;
    assert!(hub.github.app(SECOND).config().await.is_err());
    assert_eq!(shown().await["status"], "unavailable");
    hub.github.delete_app(SECOND).await.unwrap();
    assert_eq!((&shown().await["source"], &shown().await["app_id"]), (&json!("env"), &json!("99")));
}

#[tokio::test]
async fn github_creates_an_app_that_only_has_what_was_asked_for() {
    let hub = Hub::start().await;
    let started = start(&hub, NEW).await.unwrap();
    let page = format!("{}/organizations/acme/settings/apps/new?state=", hub.api.url());
    assert!(started.post_url.starts_with(&page), "{}", started.post_url);
    let manifest = json!({
        "name": "acme workflows", "url": BASE, "redirect_url": format!("{BASE}/callback"), "public": false,
        "default_permissions": {"contents": "write", "metadata": "read", "workflows": "write"}, "default_events": [],
    });
    assert_eq!(started.manifest, manifest);
    for (name, level) in
        [("administration", "write"), ("secrets", "read"), ("contents", "admin"), ("workflows", "read")]
    {
        let refused = hub.github.start_app_manifest(NEW, &asks(&[(name, level)]), &urls(), None).await;
        assert!(message(refused).contains("not possible"), "{name}: {level}");
    }
    assert!(message(hub.github.start_app_manifest(NEW, &asks(&[]), &urls(), None).await).contains("permissions"));
    for name in ["main", "Main", "", "a/b"] {
        assert!(start(&hub, name).await.is_err(), "{name}");
    }

    created(&hub);
    let before = hub.github.config().await.unwrap().unwrap();
    let state = state_of(&started);
    let app = hub.github.complete_manifest(Some("good-code"), Some(&state), BASE).await.unwrap();
    assert_eq!(app.app_slug, "acme-workflows");
    let named = hub.github.app(NEW).config().await.unwrap().unwrap();
    assert_eq!((named.app_id.as_str(), named.client_secret.as_str()), ("55", ""));
    assert!(named.private_key.contains("PRIVATE KEY"));
    hub.github.main.invalidate().await;
    assert!(hub.github.config().await.unwrap().unwrap() == before, "the main App stays as it was");
    // Once only, and not over an App that is there.
    assert!(message(hub.github.complete_manifest(Some("good-code"), Some(&state), BASE).await).contains("expired"));
    assert!(message(start(&hub, NEW).await).contains("already configured"));
}

#[tokio::test]
async fn an_app_that_was_added_meanwhile_is_not_overwritten() {
    let hub = Hub::start().await;
    created(&hub);
    let state = state_of(&start(&hub, NEW).await.unwrap());
    hub.github.save_app(NEW, &by_kms("77"), None).await.unwrap();
    let late = hub.github.complete_manifest(Some("good-code"), Some(&state), BASE).await;
    assert!(message(late).contains("configured meanwhile"));
    assert_eq!(hub.github.app(NEW).config().await.unwrap().unwrap().app_id, "77");
}

#[tokio::test]
async fn a_state_is_good_for_its_own_app_only() {
    let hub = Hub::blank(GitHubDeployment::default()).await;
    created(&hub);
    // The main App's flow needs a webhook secret, which this answer lacks.
    let main = hub.github.start_manifest(&ManifestRequest::default(), &urls(), None).await.unwrap();
    assert!(message(hub.github.complete_manifest(Some("good-code"), Some(&state_of(&main)), BASE).await)
        .contains("webhook secret"));
    assert!(hub.settings.0.lock().unwrap().is_empty());
    // Claims that name an App in the main one's flow, or none in another's.
    for (kind, target) in [("manifest", Some(NEW)), ("named-manifest", None), ("named-manifest", Some("main"))] {
        let expires = chrono::Utc::now().timestamp() + 60;
        let mut claims = json!({"n": "x", "a": "", "e": expires, "k": kind, "r": true, "w": "", "u": hub.api.url()});
        if let Some(target) = target {
            claims["t"] = json!(target);
        }
        let codec = hub.github.main.overrides.codec();
        let state = codec.seal("manifest_state", &claims.to_string(), BASE).await.unwrap();
        let refused = hub.github.complete_manifest(Some("good-code"), Some(&state), BASE).await;
        assert!(message(refused).contains("expired or was not issued"), "{kind} {target:?}");
    }
    assert!(hub.settings.0.lock().unwrap().is_empty());
}
