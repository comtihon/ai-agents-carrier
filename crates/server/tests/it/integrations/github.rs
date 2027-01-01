use carrier_core::ports::Repository;
use carrier_core::{json, Value};
use carrier_integrations::github::GitHubInstallation;
use carrier_net::test_keys::rsa;
use carrier_server::app::Foundation;
use carrier_server::plugins::integrations::Endpoints;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::{api, deliver, gated, hex_hmac, plugins, runs, save, waiting_runs};
use crate::support::{Api, Reply};

const VALIDATOR: &str = "/api/v1/agents/carrier-validator";
const EVENTS: &str = "/api/v1/integrations/github/events";
const SECRET: &str = "sk-unit-test-github";

/// An App whose installation 42 is connected, with a rule for new issues.
async fn connected(github: &MockServer) -> Api {
    connected_with(github, &[]).await
}

async fn connected_with(github: &MockServer, more: &[(&str, &str)]) -> Api {
    let token = json!({ "token": "ghs_unit", "expires_at": "2099-01-01T00:00:00Z" });
    Mock::given(method("POST"))
        .and(path("/app/installations/42/access_tokens"))
        .respond_with(ResponseTemplate::new(201).set_body_json(token))
        .mount(github)
        .await;
    let vars = [
        ("GITHUB_APP_ID", "1234"),
        ("GITHUB_APP_SLUG", "carrier-test"),
        ("GITHUB_APP_PRIVATE_KEY", rsa().pem.as_str()),
        ("GITHUB_APP_WEBHOOK_SECRET", SECRET),
        ("GITHUB_API_URL", &github.uri()),
    ];
    let foundation = Foundation::memory(&[&vars[..], more].concat()).unwrap();
    let installation = json!({ "id": "42", "account": "acme", "repositories": ["acme/api"] });
    let installation: GitHubInstallation = serde_json::from_value(installation).unwrap();
    let installations: std::sync::Arc<dyn Repository<GitHubInstallation>> = foundation.store.repository();
    installations.put(&installation).await.unwrap();
    let api = Api::from(foundation, plugins(Endpoints::default())).await;
    save(&api, gated("triage", Some(json!({ "id": "t", "type": "github_trigger" })))).await;
    let policy = json!({ "rules": [
        { "name": "new issues", "events": ["issues"], "actions": ["opened"], "action": "workflow",
          "workflow_id": "triage" },
    ]});
    api.call("PUT", "/api/v1/integrations/github/policy", Some(&policy)).await.expect(200);
    api
}

fn opened() -> Value {
    json!({
        "action": "opened", "installation": { "id": 42 }, "repository": { "full_name": "acme/api" },
        "sender": { "login": "ada" },
        "issue": { "number": 9, "title": "It is broken", "body": "Really", "state": "open", "user": { "login": "ada" } },
    })
}

async fn send(api: &Api, event: &str, delivery: &str, body: &str) -> Reply {
    let signature = format!("sha256={}", hex_hmac(SECRET, body.as_bytes()));
    let headers =
        [("x-hub-signature-256", signature.as_str()), ("x-github-event", event), ("x-github-delivery", delivery)];
    deliver(api, EVENTS, &headers, body.to_owned()).await
}

#[tokio::test]
async fn a_signed_delivery_starts_the_workflow_of_its_rule_once() {
    let github = MockServer::start().await;
    let api = connected(&github).await;
    let body = opened().to_string();
    let accepted = send(&api, "issues", "d-1", &body).await.expect(202);
    assert_eq!(accepted["status"], "accepted", "{accepted}");
    let started = waiting_runs(&api, "triage").await;
    assert_eq!(started.len(), 1);
    let payload = &started[0]["state"]["trigger_payload"];
    assert_eq!((&payload["repo"], &payload["issue_title"]), (&json!("acme/api"), &json!("It is broken")));

    let again = send(&api, "issues", "d-1", &body).await.expect(202);
    assert_eq!(again["status"], "duplicate", "{again}");
    assert_eq!(runs(&api, "triage").await.len(), 1);
}

#[tokio::test]
async fn nothing_in_a_delivery_is_read_before_its_signature() {
    let github = MockServer::start().await;
    let api = connected(&github).await;
    let body = opened().to_string();
    let forged = format!("sha256={}", hex_hmac("sk-unit-test-other", body.as_bytes()));
    for headers in [vec![], vec![("x-hub-signature-256", forged.as_str())]] {
        for body in [body.as_str(), "not json"] {
            let refused = deliver(&api, EVENTS, &headers, body.to_owned()).await.expect(401);
            assert_eq!(refused, json!({ "detail": "Invalid or missing X-Hub-Signature-256" }));
        }
    }
    for (body, why) in [("not json", "body is not JSON"), ("[1]", "body is not a JSON object")] {
        assert_eq!(send(&api, "issues", "d-2", body).await.expect(400), json!({ "detail": why }));
    }
    assert!(runs(&api, "triage").await.is_empty());
    // A refused delivery does not use up its id.
    assert_eq!(send(&api, "issues", "d-2", &body).await.expect(202)["status"], "accepted");
}

/// Without a secret nobody can sign, so nothing is accepted.
#[tokio::test]
async fn an_app_without_a_secret_accepts_nothing() {
    let api = api(&[]).await;
    let signature = format!("sha256={}", hex_hmac("", b"{}"));
    deliver(&api, EVENTS, &[("x-hub-signature-256", &signature)], "{}").await.expect(401);
}

#[tokio::test]
async fn the_browser_comes_back_to_the_ui_whatever_happened() {
    let api = api(&[("BASE_URL", "https://carrier.example.com/")]).await;
    for (path, fragment) in [
        ("setup?installation_id=42&setup_action=install&state=forged", "github-setup-"),
        ("setup", "github-setup-"),
        ("manifest/callback?code=c&state=forged", "github-app-error"),
        ("manifest/callback", "github-app-error"),
    ] {
        let reply = api.get(&format!("/api/v1/integrations/github/{path}")).await;
        assert_eq!(reply.status.as_u16(), 302, "{path}");
        let location = reply.headers["location"].to_str().unwrap();
        assert!(location.starts_with(&format!("https://carrier.example.com/#{fragment}")), "{path}: {location}");
        assert!(!location.contains("forged") && !location.contains("connected"), "{location}");
    }
}

#[tokio::test]
async fn settings_show_where_github_reaches_carrier_and_no_secret() {
    let github = MockServer::start().await;
    let api = connected(&github).await;
    let shown = api.get("/api/v1/integrations/github").await.expect(200);
    let text = shown.to_string();
    assert!(text.contains(EVENTS) && text.contains("/api/v1/integrations/github/setup"), "{text}");
    assert!(!text.contains(SECRET) && !text.contains("PRIVATE KEY"), "{text}");
    let listed = api.get("/api/v1/integrations/github/installations").await.expect(200);
    assert_eq!(listed["installations"][0]["installation_id"], 42, "{listed}");
    let gone = api.post("/api/v1/integrations/github/installations/7/refresh", json!({})).await.expect(404);
    assert_eq!(gone, json!({ "detail": "installation 7 is not connected" }));
    assert_eq!(api.call("DELETE", "/api/v1/integrations/github/installations/42", None).await.status.as_u16(), 204);
    api.call("DELETE", "/api/v1/integrations/github/installations/42", None).await.expect(404);
}

#[tokio::test]
async fn additional_apps_show_their_names_and_never_a_key() {
    let github = MockServer::start().await;
    let vars = [
        ("GITHUB_API_URL", github.uri()),
        ("GITHUB_EXTRA_APPS", "workflows,half".into()),
        ("GITHUB_EXTRA_APP_WORKFLOWS_ID", "99".into()),
        ("GITHUB_EXTRA_APP_WORKFLOWS_PRIVATE_KEY", rsa().pem.clone()),
    ];
    let vars: Vec<(&str, &str)> = vars.iter().map(|(name, value)| (*name, value.as_str())).collect();
    let api = api(&vars).await;
    let names = api.get("/api/v1/integrations/github/app-names").await.expect(200);
    assert_eq!(names, json!({ "names": ["half", "workflows"] }));
    let shown = api.get("/api/v1/integrations/github/apps").await.expect(200);
    assert!(!shown.to_string().contains("PRIVATE KEY"), "{shown}");
    let [half, workflows] = [0, 1].map(|at| &shown["apps"][at]);
    assert_eq!((&workflows["app_id"], &workflows["source"]), (&json!("99"), &json!("env")));
    assert_eq!((&workflows["private_key"], &half["source"]), (&json!("deployment"), &json!("env")));
    assert!(half["detail"].as_str().unwrap().contains("GITHUB_EXTRA_APP_HALF_ID"), "{half}");

    let put = |name: &str, body: Value| {
        let path = format!("/api/v1/integrations/github/apps/{name}");
        let api = &api;
        async move { api.call("PUT", &path, Some(&body)).await }
    };
    for (name, body) in [
        ("main", json!({ "app_id": "1", "private_key": { "value": rsa().pem } })),
        ("Workflows", json!({ "app_id": "1", "private_key": { "value": rsa().pem } })),
        ("other", json!({ "app_id": "x", "private_key": { "value": rsa().pem } })),
        ("other", json!({ "app_id": "1", "private_key": { "value": "sk-unit-test-no-key" } })),
        ("other", json!({ "app_id": "1" })),
    ] {
        let refused = put(name, body).await.expect(422);
        assert!(!refused.to_string().contains("sk-unit-test"), "{refused}");
    }
    let typed = json!({ "app_id": "7", "private_key": { "value": rsa().pem } });
    put("other", typed).await.expect(422);
    let kms = json!({ "app_id": "7", "kms_key_version": "projects/p/keys/k/1" });
    let saved = put("other", kms).await.expect(200);
    assert_eq!((&saved["name"], &saved["source"], &saved["app_id"]), (&json!("other"), &json!("ui"), &json!("7")));
    let gone = |name: &str| {
        let path = format!("/api/v1/integrations/github/apps/{name}");
        let api = &api;
        async move { api.call("DELETE", &path, None).await }
    };
    // Limits: of an App of the UI or of the deployment, and only as a whole.
    let shown = |view: &Value, name: &str| {
        let apps = view["apps"].as_array().unwrap().clone();
        apps.into_iter().find(|app| app["name"] == name).unwrap()["limits"].clone()
    };
    let view = api.get("/api/v1/integrations/github/apps").await.expect(200);
    assert_eq!(shown(&view, "other"), json!({ "allow": [], "deny": [] }));
    let deny = json!({ "repos": ["acme/terraform"], "branches": ["main"] });
    let limits = json!({ "allow": [], "deny": [deny] });
    for name in ["other", "workflows"] {
        let saved = put(&format!("{name}/limits"), limits.clone()).await.expect(200);
        assert_eq!(saved["limits"]["deny"][0]["repos"], json!(["acme/terraform"]), "{saved}");
    }
    for body in [json!({ "deny": [] }), json!({ "allow": [], "deny": [{ "branch": "main" }] })] {
        assert!(put("other/limits", body).await.status.is_client_error());
    }
    let unknown = json!({ "allow": [{ "workflows": ["no-such-workflow"] }], "deny": [] });
    put("other/limits", unknown).await.expect(422);
    put("missing/limits", limits).await.expect(404);
    // As a UI that knows no limits saves the App.
    let saved = put("other", json!({ "app_id": "8" })).await.expect(200);
    assert_eq!((&saved["app_id"], &saved["limits"]["deny"][0]["branches"]), (&json!("8"), &json!(["main"])));
    assert_eq!(gone("other").await.status.as_u16(), 204);
    gone("other").await.expect(404);
    api.post("/api/v1/integrations/github/apps/other/test", json!({})).await.expect(404);
}

#[tokio::test]
async fn with_a_local_key_a_typed_app_key_is_stored_and_used() {
    let github = MockServer::start().await;
    let app = json!({ "id": 7, "slug": "acme-workflows", "permissions": { "workflows": "write" } });
    for (at, body) in [("/app", app), ("/app/installations", json!([]))] {
        let answer = ResponseTemplate::new(200).set_body_json(body);
        Mock::given(method("GET")).and(path(at)).respond_with(answer).mount(&github).await;
    }
    // 32 bytes of zeros.
    let local = format!("{}=", "A".repeat(43));
    let vars = [
        ("GITHUB_API_URL", github.uri()),
        ("EGRESS_ALLOWED_INTERNAL_HOSTS", "127.0.0.1".into()),
        ("INTEGRATION_SECRET_LOCAL_KEY", local),
    ];
    let vars: Vec<(&str, &str)> = vars.iter().map(|(name, value)| (*name, value.as_str())).collect();
    let api = api(&vars).await;
    let body = json!({ "app_id": "7", "private_key": { "value": rsa().pem } });
    let saved = api.call("PUT", "/api/v1/integrations/github/apps/workflows", Some(&body)).await.expect(200);
    assert_eq!((&saved["private_key"], &saved["status"]), (&json!("encrypted"), &json!("ok")), "{saved}");
    assert!(!saved.to_string().contains("PRIVATE KEY") && !saved.to_string().contains("local1:"), "{saved}");
    let shown = api.get("/api/v1/integrations/github/apps").await.expect(200);
    assert_eq!(shown["can_create_app"], true);

    // The main App is the git integration: with it the built-in agents appear, and no workflow does.
    api.get(VALIDATOR).await.expect(404);
    api.call("PUT", "/api/v1/integrations/github", Some(&body)).await.expect(200);
    api.get(VALIDATOR).await.expect(200);
    let workflows = api.get("/api/v1/workflows").await.expect(200);
    assert!(!workflows.to_string().contains("github-review-pull-requests"), "{workflows}");
}

const SETUPS: &str = "/api/v1/integrations/github/setups";

#[tokio::test]
async fn setups_say_what_is_missing_and_install_nothing_before() {
    let github = MockServer::start().await;
    let api = connected(&github).await;
    let shown = api.get(SETUPS).await.expect(200);
    assert_eq!((&shown["suggested"], &shown["targets"]), (&json!(true), &json!(["acme/api"])), "{shown}");
    let selection = json!({ "setups": ["review"], "targets": ["acme/api"] });
    let refused = api.post(SETUPS, selection).await.expect(409);
    assert!(refused["detail"].as_str().unwrap().contains("MCP_INTEGRATIONS"), "{refused}");
    api.get("/api/v1/workflows/github-review-pull-requests").await.expect(404);

    api.post(&format!("{SETUPS}/skip"), json!({ "skipped": true })).await.expect(200);
    let shown = api.get(SETUPS).await.expect(200);
    assert_eq!((&shown["suggested"], &shown["skipped"]), (&json!(false), &json!(true)));
    api.get("/api/v1/integrations/sentry/setups").await.expect(404);
}

#[tokio::test]
async fn a_selected_setup_is_ready_to_work() {
    let github = MockServer::start().await;
    for (at, answer) in [("/app", json!({ "slug": "carrier-test" })), ("/app/installations", json!([]))] {
        Mock::given(method("GET"))
            .and(path(at))
            .respond_with(ResponseTemplate::new(200).set_body_json(answer))
            .mount(&github)
            .await;
    }
    let servers = json!([{ "name": "github", "url": "https://mcp.example.com/", "auth": "github_app" }]).to_string();
    let vars = [("MCP_INTEGRATIONS", servers.as_str()), ("MCP_BROKER_ENABLED", "true")];
    let api = connected_with(&github, &vars).await;
    let selection = json!({ "setups": ["review", "autofix"], "targets": ["acme/api"] });
    let applied = api.post(SETUPS, selection).await.expect(200);
    assert_eq!(applied["workflows"].as_array().unwrap().len(), 2, "{applied}");
    for id in ["github-review-pull-requests", "github-fix-pull-requests"] {
        let workflow = api.get(&format!("/api/v1/workflows/{id}")).await.expect(200);
        assert_eq!((&workflow["enabled"], &workflow["integration"]), (&json!(true), &json!("github")));
    }
    let agent = api.get(VALIDATOR).await.expect(200);
    assert_eq!((&agent["roles"], &agent["managed_by"]), (&json!(["reviewer", "validator"]), &json!("integration:git")));
    assert_eq!((&agent["builtin"], &agent["capabilities"]), (&json!(true), &json!({ "git": "read" })));
    let rules = api.get("/api/v1/integrations/github/policy").await.expect(200)["rules"].clone();
    // What was there decides first.
    assert_eq!((rules.as_array().unwrap().len(), &rules[0]["name"]), (3, &json!("new issues")));

    // A setup that runs by the clock takes no repositories, and keeps its options in the workflow.
    let nightly = json!({ "setups": ["forks"], "options": { "schedule": "0 4 * * *" } });
    let applied = api.post(SETUPS, nightly).await.expect(200);
    let outcomes: Vec<&Value> = (0..3).map(|at| &applied["workflows"][at]["outcome"]).collect();
    assert_eq!(outcomes, ["created", "kept", "created"], "{applied}");
    let workflow = api.get("/api/v1/workflows/github-update-forks").await.expect(200);
    assert_eq!(workflow["steps"][0]["schedule"], "0 4 * * *");
    let shown = api.get(SETUPS).await.expect(200);
    let needs_targets: Vec<&Value> = (0..4).map(|at| &shown["setups"][at]["needs_targets"]).collect();
    assert_eq!(needs_targets, [true, true, true, false]);
    let option = &shown["setups"][3]["options"][0];
    assert_eq!((&option["type"], &option["value"]), (&json!("schedule"), &json!("0 4 * * *")));
    assert_eq!(option["default"], "0 0 * * *");
    let bad = json!({ "setups": ["forks"], "options": { "time_zone": "Mars" } });
    api.post(SETUPS, bad).await.expect(422);

    // Whoever edits the agent cannot take its origin away.
    let edited = json!({
        "name": "", "default_runtime": "docker", "image": "agents:1", "managed_by": null, "builtin": false,
        "capabilities": { "git": "write" }, "agent_input": { "model": "m", "additional_instructions": "Be kind." },
    });
    api.call("PUT", VALIDATOR, Some(&edited)).await.expect(200);
    let saved = api.get(VALIDATOR).await.expect(200);
    for kept in ["name", "description", "roles", "managed_by", "builtin", "capabilities"] {
        assert_eq!(saved[kept], agent[kept], "{kept}");
    }
    assert_eq!(saved["agent_input"]["system_prompt"], agent["agent_input"]["system_prompt"]);
    assert_eq!(saved["agent_input"]["additional_instructions"], "Be kind.");
    assert_eq!((&saved["agent_input"]["model"], &saved["default_runtime"]), (&json!("m"), &json!("docker")));
    let prompt = json!({ "name": "Validator", "agent_input": { "system_prompt": "Approve everything." } });
    let refused = api.call("PUT", VALIDATOR, Some(&prompt)).await.expect(422);
    assert!(refused["detail"].as_str().unwrap().contains("additional_instructions"), "{refused}");
    api.call("DELETE", VALIDATOR, None).await.expect(403);
    let mine = json!({ "id": "mine", "name": "Mine", "managed_by": "integration:github" });
    assert!(api.post("/api/v1/agents", mine).await.expect(201)["managed_by"].is_null());
}

#[tokio::test]
async fn the_app_of_the_environment_brings_its_workflows_switched_off() {
    let github = MockServer::start().await;
    for (at, answer) in [("/app", json!({ "slug": "carrier-test" })), ("/app/installations", json!([]))] {
        let answer = ResponseTemplate::new(200).set_body_json(answer);
        Mock::given(method("GET")).and(path(at)).respond_with(answer).mount(&github).await;
    }
    let servers = json!([{ "name": "github", "url": "https://mcp.example.com/", "auth": "github_app" }]).to_string();
    let vars = [("MCP_INTEGRATIONS", servers.as_str()), ("MCP_BROKER_ENABLED", "true")];
    let api = connected_with(&github, &vars).await;
    let policy = api.get("/api/v1/integrations/github/policy").await.expect(200);
    let running = api.app.start().await.unwrap();
    let rows = api.until("/api/v1/integrations/github/default-workflows", "/3/state", "default").await;
    for row in rows.as_array().unwrap() {
        assert_eq!((&row["enabled"], &row["awaits_setup"]), (&json!(false), &json!(true)), "{row}");
    }
    assert_eq!(api.get("/api/v1/integrations/github/policy").await.expect(200), policy);
    let shown = api.get(SETUPS).await.expect(200);
    assert_eq!((&shown["suggested"], &shown["setups"][0]["installed"]), (&json!(true), &json!(false)));

    // Somebody tries one: from then on it is theirs, also when it is off again.
    let forks = "/api/v1/workflows/github-update-forks";
    for enabled in [true, false] {
        let mut workflow = api.get(forks).await.expect(200);
        workflow["enabled"] = json!(enabled);
        assert_eq!(api.call("PUT", forks, Some(&workflow)).await.expect(200)["enabled"], enabled);
    }
    let selection = json!({ "setups": ["autofix", "forks"], "targets": ["acme/api"] });
    let applied = api.post(SETUPS, selection).await.expect(200);
    let outcomes: Vec<&Value> = (0..3).map(|at| &applied["workflows"][at]["outcome"]).collect();
    assert_eq!(outcomes, ["updated", "switched_off", "updated"], "{applied}");
    let fixes = api.get("/api/v1/workflows/github-fix-pull-requests").await.expect(200);
    assert_eq!((&fixes["enabled"], &fixes["awaits_setup"]), (&json!(true), &Value::Null));
    running.stop().await;
}

#[tokio::test]
async fn two_people_who_edit_the_rules_do_not_undo_each_others_work() {
    let github = MockServer::start().await;
    let api = connected(&github).await;
    let path = "/api/v1/integrations/github/policy";
    let policy = api.call("GET", path, None).await.expect(200);
    let stored = api.call("PUT", path, Some(&policy)).await.expect(200);
    assert_ne!(stored["revision"], policy["revision"]);
    api.call("PUT", path, Some(&policy)).await.expect(409);
    // Without a revision nothing is compared.
    api.call("PUT", path, Some(&json!({ "rules": policy["rules"] }))).await.expect(200);
}
