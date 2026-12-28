//! Settings of the organisation are for super admins, and what is not
//! configured says so.

use axum::body::Body;
use axum::http::Request;
use carrier_auth::oidc::{OidcConfig, TokenValidator};
use carrier_core::json;
use carrier_core::model::WorkflowDefinition;
use carrier_core::ports::Repository;
use carrier_net::jws::RsaSigner;
use carrier_net::test_keys::rsa;
use carrier_net::test_server::TestServer;
use carrier_server::app::Foundation;
use carrier_server::plugins::integrations::Endpoints;

use super::{api, plugins};
use crate::support::Api;

const USERS: [(&str, &str); 8] = [
    ("AUTH_ENFORCE_PERMISSIONS", "true"),
    ("OAUTH_ENABLED", "true"),
    ("OAUTH_ISSUER", "https://id.example.com"),
    ("AUTH_ACCESS_ROLES", "[\"READER\", \"WRITER\", \"ROOT\"]"),
    ("AUTH_READ_ROLES", "[\"READER\", \"WRITER\", \"ROOT\"]"),
    ("AUTH_WRITE_ROLES", "[\"WRITER\", \"ROOT\"]"),
    ("AUTH_DELETE_ROLES", "[\"WRITER\", \"ROOT\"]"),
    ("AUTH_SUPER_ADMIN_ROLES", "[\"ROOT\"]"),
];

#[tokio::test]
async fn only_super_admins_see_or_change_settings_of_the_organisation() {
    let provider = TestServer::with(|_| (200, json!({ "keys": [rsa().jwk("k1")] }))).await;
    let mut foundation = Foundation::memory(&USERS).unwrap();
    // As carrier creates those of an integration when nobody asked for them.
    let waiting = json!({ "id": "waiting", "integration": "github", "awaits_setup": true, "enabled": false });
    let workflows: std::sync::Arc<dyn Repository<WorkflowDefinition>> = foundation.store.repository();
    workflows.insert(&serde_json::from_value(waiting).unwrap()).await.unwrap();
    let config = OidcConfig {
        issuer: Some(provider.url()),
        jwks_url: Some(format!("{}/keys", provider.url())),
        ..OidcConfig::default()
    };
    foundation.tokens = Some(TokenValidator::new(foundation.trusted.clone(), config).unwrap());
    let api = Api::from(foundation, plugins(Endpoints::default())).await;
    let token = |role: &str| {
        let claims = json!({
            "sub": role, "iss": provider.url(), "exp": chrono::Utc::now().timestamp() + 300,
            "urn:zitadel:iam:org:project:roles": { role: { "1": "example.com" } },
        });
        let header = json!({ "kid": "k1" }).as_object().unwrap().clone();
        RsaSigner::from_pem(&rsa().pem).unwrap().sign(header, &claims).unwrap()
    };
    let (writer, root) = (token("WRITER"), token("ROOT"));
    let ask = |token: &str, method: &str, path: &str| {
        let request = Request::builder().method(method).uri(format!("/api/v1/{path}"));
        let request = request.header("authorization", format!("Bearer {token}"));
        let request = request.header("content-type", "application/json").body(Body::from("{}")).unwrap();
        api.send(request)
    };
    let call = |token: &str, method: &str, path: &str| ask(token, method, &format!("integrations/{path}"));
    for (method, path) in [
        ("GET", "github"),
        ("PUT", "github"),
        ("DELETE", "github"),
        ("POST", "github/test"),
        ("GET", "github/install-url"),
        ("POST", "github/manifest"),
        ("GET", "github/installations"),
        ("POST", "github/installations/1/refresh"),
        ("DELETE", "github/installations/1"),
        ("GET", "github/apps"),
        ("PUT", "github/apps/workflows"),
        ("DELETE", "github/apps/workflows"),
        ("POST", "github/apps/workflows/test"),
        ("POST", "github/apps/workflows/manifest"),
        ("GET", "github/policy"),
        ("PUT", "github/policy"),
        ("GET", "sentry"),
        ("PUT", "sentry"),
        ("DELETE", "sentry"),
        ("GET", "gbrain"),
        ("PUT", "gbrain"),
        ("DELETE", "gbrain"),
        ("GET", "gbrain/teams/t"),
        ("PUT", "gbrain/teams/t"),
        ("DELETE", "gbrain/teams/t"),
        ("GET", "gbrain/server-jobs"),
    ] {
        let refused = call(&writer, method, path).await.expect(403);
        assert_eq!(refused, json!({ "detail": "Integration settings need super admin" }), "{method} {path}");
    }
    for (method, path) in [("GET", ""), ("POST", ""), ("POST", "/check"), ("POST", "/skip")] {
        call(&writer, method, &format!("github/setups{path}")).await.expect(403);
    }
    // It has no owner, and still not everybody may see or change it.
    for method in ["GET", "PUT", "DELETE"] {
        ask(&writer, method, "workflows/waiting").await.expect(404);
    }
    ask(&root, "GET", "workflows/waiting").await.expect(200);
    for path in ["github", "github/apps", "github/policy", "github/setups", "sentry", "gbrain"] {
        call(&root, "GET", path).await.expect(200);
    }
    assert_eq!(call(&writer, "GET", "gbrain/brains").await.expect(200)["can_configure"], false);
    assert_eq!(call(&root, "GET", "gbrain/brains").await.expect(200)["can_configure"], true);
    call(&writer, "GET", "mcp/access-presets").await.expect(200);
    // Whoever edits workflows chooses among the names.
    assert_eq!(call(&writer, "GET", "github/app-names").await.expect(200), json!({ "names": [] }));
    call(&token("READER"), "GET", "github/app-names").await.expect(403);
}

#[tokio::test]
async fn health_names_what_is_not_configured() {
    let api = api(&[]).await;
    for name in ["brain", "sentry"] {
        let health = api.get(&format!("/health/{name}")).await.expect(200);
        assert_eq!(health["status"], "not_configured", "{name}: {health}");
    }
}
