//! What needs an integration, and turning one off.

use super::*;
use crate::access::{Guarded, ADMINS_WRITE};

const SECRET: &str = "sk-unit-test-sentry";
const DEPLOYED: [(&str, &str); 3] =
    [("SENTRY_ORG", "acme"), ("SENTRY_AUTH_TOKEN", "sk-unit-test-token"), ("SENTRY_CLIENT_SECRET", SECRET)];

fn path(name: &str, what: &str) -> String {
    format!("/api/v1/integrations/{name}/{what}")
}

async fn hook(api: &Api) -> u16 {
    let signature = hex_hmac(SECRET, b"{}");
    let headers = [("sentry-hook-signature", signature.as_str()), ("sentry-hook-resource", "installation")];
    deliver(api, "/api/v1/sentry/webhook", &headers, "{}").await.status.as_u16()
}

#[tokio::test]
async fn an_integration_names_what_needs_it() {
    let api = api(&DEPLOYED).await;
    save(&api, gated("fix", Some(json!({ "id": "t", "type": "sentry_trigger" })))).await;
    save(&api, gated("other", None)).await;
    let agent = json!({ "id": "writer", "name": "Writer", "brain_access": "write" });
    api.post("/api/v1/agents", agent).await.expect(201);

    let sentry = api.get(&path("sentry", "dependents")).await.expect(200);
    assert_eq!(sentry["workflows"].as_array().unwrap().len(), 1, "{sentry}");
    assert_eq!((&sentry["workflows"][0]["id"], &sentry["agents"]), (&json!("fix"), &json!([])));
    // The deployment set it up, so the page cannot delete it.
    assert_eq!(
        (&sentry["configured"], &sentry["enabled"], &sentry["deletable"]),
        (&json!(true), &json!(true), &json!(false))
    );
    let read = json!({ "id": "read", "type": "git", "operation": "read_change" });
    save(&api, gated("reading", Some(read))).await;
    let github = api.get(&path("github", "dependents")).await.expect(200);
    assert_eq!(github["workflows"][0]["reason"], "step 'read' (git)", "{github}");
    let gbrain = api.get(&path("gbrain", "dependents")).await.expect(200);
    assert_eq!((&gbrain["configured"], &gbrain["agents"][0]["id"]), (&json!(false), &json!("writer")));
    api.get(&path("slack", "dependents")).await.expect(404);
}

#[tokio::test]
async fn an_integration_that_is_off_does_nothing_and_keeps_its_settings() {
    let api = api(&DEPLOYED).await;
    assert_eq!(hook(&api).await, 202);
    let off = api.call("PUT", &path("sentry", "enabled"), Some(&json!({ "enabled": false }))).await.expect(200);
    assert_eq!((&off["enabled"], &off["configured"]), (&json!(false), &json!(true)));
    assert_eq!(hook(&api).await, 401);
    assert_eq!(api.get("/api/v1/integrations/sentry").await.expect(200)["org"], "acme");
    // Removing the override of the settings does not turn it on again.
    api.call("DELETE", "/api/v1/integrations/sentry", None).await;
    assert_eq!(hook(&api).await, 401);
    api.call("PUT", &path("sentry", "enabled"), Some(&json!({ "enabled": true }))).await.expect(200);
    assert_eq!(hook(&api).await, 202);
}

#[tokio::test]
async fn each_integration_can_be_turned_off_and_on() {
    let api = api(&[]).await;
    for name in ["github", "sentry", "gbrain"] {
        for enabled in [false, true] {
            let body = json!({ "enabled": enabled });
            let now = api.call("PUT", &path(name, "enabled"), Some(&body)).await.expect(200);
            assert_eq!(now["enabled"], enabled, "{name}");
        }
    }
}

#[tokio::test]
async fn only_super_admins_see_and_switch_them() {
    let guarded = Guarded::with(&ADMINS_WRITE, plugins(Endpoints::default())).await;
    let (ann, root) = (guarded.token("ann", "WRITER"), guarded.token("root", "ADMIN"));
    let body = json!({ "enabled": false });
    guarded.call(Some(&ann), "GET", &path("github", "dependents"), json!({})).await.expect(403);
    guarded.call(Some(&ann), "PUT", &path("github", "enabled"), body).await.expect(403);
    guarded.call(Some(&root), "GET", &path("github", "dependents"), json!({})).await.expect(200);
}
