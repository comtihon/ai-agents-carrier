use url::Url;

use super::*;
use crate::github::fixture::{Hub, KEY_VERSION, WEBHOOK_SECRET};
use crate::github::manifest::APP_EVENTS;
use crate::github::GitHubDeployment;

const BASE: &str = "https://carrier.example.com";

fn urls() -> CarrierUrls {
    CarrierUrls {
        base: BASE.into(),
        events: format!("{BASE}/events"),
        setup: format!("{BASE}/setup"),
        manifest_callback: format!("{BASE}/callback"),
    }
}

fn state_of(url: &str) -> String {
    let url = Url::parse(url).unwrap();
    let state = url.query_pairs().find(|(name, _)| name == "state").unwrap().1.into_owned();
    state
}

fn install(id: u64, state: Option<String>) -> SetupQuery {
    SetupQuery { installation_id: Some(id.to_string()), setup_action: Some("install".into()), state, code: None }
}

fn message<T: std::fmt::Debug>(result: Result<T>) -> String {
    result.unwrap_err().to_string()
}

async fn app() -> Hub {
    let hub = Hub::blank(GitHubDeployment::default()).await;
    hub.github.save(&hub.app(), None).await.unwrap();
    hub
}

#[tokio::test]
async fn an_installation_is_read_from_github_and_stored() {
    let hub = app().await;
    let url = hub.github.install_url(Some("admin@example.com")).await.unwrap();
    assert!(url.starts_with(&format!("{}/apps/carrier-test/installations/new?state=", hub.api.url())));
    let query = install(42, Some(state_of(&url)));
    assert_eq!(hub.github.complete_setup(&query).await.unwrap(), SetupStatus::Installed);
    let stored = hub.github.installation(42).await.unwrap().unwrap().details;
    assert_eq!((stored.account.as_str(), stored.created_by.as_deref()), ("acme", Some("admin@example.com")));
    assert_eq!(stored.repositories, ["acme/api", "acme/web"]);
    // The state works once.
    assert!(message(hub.github.complete_setup(&query).await).contains("expired or was not issued"));
}

#[tokio::test]
async fn forged_expired_and_foreign_installations_are_refused() {
    let hub = app().await;
    let state = state_of(&hub.github.install_url(None).await.unwrap());
    let forged = format!("{}.{}", state.split('.').next().unwrap(), "A".repeat(43));
    let config = hub.github.require().await.unwrap();
    let old = json!({"n": "x", "a": "", "e": Utc::now().timestamp() - 1});
    let old = signature::seal_claims(&state_key(&config), &old);
    for state in [None, Some(String::new()), Some(forged), Some(old)] {
        assert!(message(hub.github.complete_setup(&install(42, state)).await).contains("expired"));
    }
    assert!(message(hub.github.complete_setup(&install(999, Some(state))).await).contains("does not belong"));
    assert!(hub.github.installations().await.unwrap().is_empty());
}

#[tokio::test]
async fn updates_of_known_installations_need_no_state() {
    let hub = Hub::start().await;
    let update = |id: u64| SetupQuery { setup_action: Some("update".into()), ..install(id, None) };
    assert_eq!(hub.github.complete_setup(&update(42)).await.unwrap(), SetupStatus::Updated);
    let repositories = hub.github.installation(42).await.unwrap().unwrap().details.repositories;
    assert_eq!(repositories, ["acme/api", "acme/web"]);
    assert!(hub.github.complete_setup(&update(43)).await.is_err());
    let request = SetupQuery { setup_action: Some("request".into()), ..Default::default() };
    assert_eq!(hub.github.complete_setup(&request).await.unwrap(), SetupStatus::Requested);
    assert_eq!(hub.github.refresh_installation(42).await.unwrap().installation_id, 42);
    assert!(matches!(hub.github.refresh_installation(7).await, Err(Error::NotFound(_))));
}

#[tokio::test]
async fn a_user_who_cannot_see_the_installation_is_refused() {
    let hub = app().await;
    let oauth = GitHubSettingsRequest {
        client_id: Some("Iv1.x".into()),
        client_secret: Some(SecretInput::typed("gh-client-secret")),
        ..Default::default()
    };
    hub.github.save(&oauth, None).await.unwrap();
    hub.api.on("POST /login/oauth/access_token", 200, json!({"access_token": "ghu_user"}));
    hub.api.on("GET /user/installations", 200, json!({"installations": [{"id": 1}]}));
    let query = || async {
        let state = state_of(&hub.github.install_url(None).await.unwrap());
        SetupQuery { code: Some("c0de".into()), ..install(42, Some(state)) }
    };
    assert!(message(hub.github.complete_setup(&query().await).await).contains("cannot see"));
    hub.api.on("GET /user/installations", 200, json!({"installations": [{"id": 42}]}));
    assert_eq!(hub.github.complete_setup(&query().await).await.unwrap(), SetupStatus::Installed);
}

#[tokio::test]
async fn the_install_link_needs_a_slug_and_a_webhook_secret() {
    let hub = Hub::blank(GitHubDeployment::default()).await;
    let bare = GitHubSettingsRequest { app_slug: None, webhook_secret: None, ..hub.app() };
    hub.github.save(&bare, None).await.unwrap();
    assert!(message(hub.github.install_url(None).await).contains("slug"));
    let slug = GitHubSettingsRequest { app_slug: Some("x".into()), ..Default::default() };
    hub.github.save(&slug, None).await.unwrap();
    assert!(message(hub.github.install_url(None).await).contains("webhook secret"));
}

async fn start(hub: &Hub, request: ManifestRequest) -> Result<ManifestStart> {
    hub.github.start_manifest(&request, &urls(), Some("root@example.com")).await
}

#[tokio::test]
async fn the_manifest_asks_for_what_carrier_needs() {
    let hub = Hub::blank(GitHubDeployment::default()).await;
    let started = start(&hub, ManifestRequest::default()).await.unwrap();
    let manifest = &started.manifest;
    assert_eq!(manifest["name"], "carrier (carrier.example.com)");
    assert_eq!(manifest["hook_attributes"], json!({"url": format!("{BASE}/events"), "active": true}));
    assert_eq!((&manifest["public"], &manifest["setup_on_update"]), (&json!(false), &json!(true)));
    assert_eq!(manifest["default_permissions"]["issues"], "write");
    assert_eq!(manifest["default_permissions"]["actions"], "write");
    assert_eq!(manifest["default_events"], json!(APP_EVENTS));
    assert!(!manifest.to_string().contains("secret"));
    assert!(started.post_url.starts_with(&format!("{}/settings/apps/new?state=", hub.api.url())));
    let enterprise = ManifestRequest {
        org: Some("acme-corp".into()),
        web_url: Some("https://git.corp.example".into()),
        ..Default::default()
    };
    let started = start(&hub, enterprise).await.unwrap();
    assert!(started.post_url.starts_with("https://git.corp.example/organizations/acme-corp/settings/apps/new?"));
    let evil = ManifestRequest { org: Some("acme/../evil".into()), ..Default::default() };
    assert!(message(start(&hub, evil).await).contains("organization"));
}

fn script_conversion(hub: &Hub, pem: &str) {
    hub.api.on(
        "POST /app-manifests/good-code/conversions",
        201,
        json!({"id": 98765, "slug": "new-app", "client_id": "Iv1.m", "client_secret": "manifest-client-secret",
               "webhook_secret": "manifest-webhook-secret", "pem": pem}),
    );
}

#[tokio::test]
async fn wrong_and_reused_manifest_states_are_refused() {
    let hub = Hub::blank(GitHubDeployment::default()).await;
    let state = state_of(&start(&hub, ManifestRequest::default()).await.unwrap().post_url);
    let complete = |state: Option<String>, base: &'static str| {
        let github = hub.github.clone();
        async move { github.complete_manifest(Some("good-code"), state.as_deref(), base).await }
    };
    for bad in [None, Some(String::new()), Some("not-a-state".into()), Some(format!("{state}A"))] {
        assert!(message(complete(bad, BASE).await).contains("expired or was not issued"));
    }
    let elsewhere = complete(Some(state.clone()), "https://other.example.com").await;
    assert!(message(elsewhere).contains("expired or was not issued"));
    // GitHub refuses the code; the state is used up all the same.
    assert!(message(complete(Some(state.clone()), BASE).await).contains("HTTP 404"));
    assert!(message(complete(Some(state), BASE).await).contains("expired or was not issued"));
    assert_eq!(hub.api.calls("POST /app-manifests").await.len(), 1);
    assert!(hub.settings.0.lock().unwrap().is_empty());
}

#[tokio::test]
async fn an_unusable_answer_is_not_stored_and_not_quoted() {
    let hub = Hub::blank(GitHubDeployment::default()).await;
    script_conversion(&hub, "broken-private-key");
    let state = state_of(&start(&hub, ManifestRequest::default()).await.unwrap().post_url);
    let error = message(hub.github.complete_manifest(Some("good-code"), Some(&state), BASE).await);
    assert!(error.contains("PEM") && !error.contains("broken"), "{error}");
    assert!(hub.settings.0.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_configured_app_is_replaced_only_explicitly() {
    let deployment = GitHubDeployment {
        app_id: "777".into(),
        kms_key_version: KEY_VERSION.into(),
        webhook_secret: WEBHOOK_SECRET.into(),
        ..Default::default()
    };
    for hub in [Hub::start().await, Hub::blank(deployment).await] {
        let refused = start(&hub, ManifestRequest::default()).await;
        assert!(matches!(&refused, Err(Error::Conflict(m)) if m.contains("already configured")));
        start(&hub, ManifestRequest { replace: true, ..Default::default() }).await.unwrap();
    }
    let hub = Hub::blank(GitHubDeployment::default()).await;
    let state = state_of(&start(&hub, ManifestRequest::default()).await.unwrap().post_url);
    hub.github.save(&hub.app(), None).await.unwrap();
    let late = hub.github.complete_manifest(Some("good-code"), Some(&state), BASE).await;
    assert!(message(late).contains("configured meanwhile"));
}
