use super::*;
use crate::github::fixture::{installation, with, Hub, KEY_VERSION, WEBHOOK_SECRET};
use crate::shared::secrets::SecretInput;
use crate::shared::settings::Source;

fn deployment() -> GitHubDeployment {
    GitHubDeployment {
        app_id: "777".into(),
        app_slug: "env-app".into(),
        kms_key_version: KEY_VERSION.into(),
        webhook_secret: WEBHOOK_SECRET.into(),
        installation_id: "456".into(),
        ..Default::default()
    }
}

fn message<T>(result: Result<T>) -> String {
    match result {
        Ok(_) => panic!("should have been refused"),
        Err(error) => error.to_string(),
    }
}

#[tokio::test]
async fn typed_secrets_are_stored_encrypted_and_never_shown() {
    let hub = Hub::start().await;
    let doc = hub.settings.0.lock().unwrap()["github"].clone();
    assert!(doc.fields["webhook_secret"]["secret_enc"].as_str().unwrap().starts_with("kms1:"));
    assert!(!json!(doc).to_string().contains(WEBHOOK_SECRET));
    let config = hub.github.require().await.unwrap();
    assert!(config.source == Source::Ui && config.webhook_secret == WEBHOOK_SECRET);
    let view = json!(hub.github.describe("https://c/events", "https://c/setup").await.unwrap());
    assert!(!view.to_string().contains(WEBHOOK_SECRET));
    for (field, value) in [
        ("webhook_secret", json!("encrypted")),
        ("can_install", json!(true)),
        ("can_create_app", json!(true)),
        ("status", json!("ok")),
        ("source", json!("ui")),
        ("app_id", json!("1234")),
        ("app_slug", json!("carrier-test")),
        ("webhook_url", json!("https://c/events")),
    ] {
        assert_eq!(view[field], value, "{field}: {view}");
    }
}

#[tokio::test]
async fn unusable_settings_are_refused() {
    let hub = Hub::blank(Default::default()).await;
    let refused = |request: GitHubSettingsRequest| {
        let github = hub.github.clone();
        async move { message(github.save(&request, None).await) }
    };
    let key = |pem: &str| GitHubSettingsRequest {
        app_id: Some("1".into()),
        private_key: Some(SecretInput::typed(pem)),
        ..Default::default()
    };
    assert!(refused(key("not a key")).await.contains("PEM"));
    assert!(refused(key("")).await.contains("KMS key version or its private key"));
    assert!(refused(GitHubSettingsRequest { app_id: Some("abc".into()), ..hub.app() }).await.contains("App ID"));
    assert!(refused(GitHubSettingsRequest { app_slug: Some("a/b".into()), ..hub.app() }).await.contains("slug"));
    assert!(hub.settings.0.lock().unwrap().is_empty());
}

#[tokio::test]
async fn an_override_wins_and_deleting_it_reverts() {
    let hub = Hub::blank(deployment()).await;
    assert!(hub.github.require().await.unwrap().source == Source::Env);
    let view = json!(hub.github.describe("u", "s").await.unwrap());
    assert_eq!((&view["webhook_secret"], &view["source"]), (&json!("deployment"), &json!("env")));
    // The deployment's secrets are never copied.
    let mut request = GitHubSettingsRequest { app_id: Some("888".into()), ..Default::default() };
    assert!(message(hub.github.save(&request, None).await).contains("webhook secret"));
    request.webhook_secret = Some(SecretInput::typed("ui-secret"));
    hub.github.save(&request, None).await.unwrap();
    let config = hub.github.require().await.unwrap();
    assert_eq!((config.app_id.as_str(), config.app_slug.as_str()), ("888", "env-app"));
    assert_eq!(config.webhook_secret, "ui-secret");
    hub.github.delete().await.unwrap();
    assert!(hub.github.require().await.unwrap().source == Source::Env);
}

#[tokio::test]
async fn deliveries_need_a_prefixed_hmac() {
    let hub = Hub::start().await;
    let body = br#"{"action":"completed"}"#;
    let hex = signature::sign(WEBHOOK_SECRET, body);
    for (header, body, valid) in [
        (Some(format!("sha256={hex}")), &body[..], true),
        (Some(format!("sha256={hex}")), b"{}", false),
        (Some(hex.clone()), body, false),
        (Some(format!("sha1={hex}")), body, false),
        (Some(format!("sha256={}", signature::sign("other", body))), body, false),
        (None, body, false),
    ] {
        assert_eq!(hub.github.verify_signature(body, header.as_deref()).await, valid, "{header:?}");
    }
    let open = Hub::blank(Default::default()).await;
    open.github.save(&GitHubSettingsRequest { webhook_secret: None, ..open.app() }, None).await.unwrap();
    let empty = format!("sha256={}", signature::sign("", body));
    assert!(!open.github.verify_signature(body, Some(&empty)).await);
    let status = json!(open.github.test_connection().await);
    assert!(status["detail"].as_str().unwrap().contains("no webhook secret"), "{status}");
}

#[tokio::test]
async fn the_connection_test() {
    let hub = Hub::start().await;
    let status = json!(hub.github.test_connection().await);
    assert_eq!(
        status,
        json!({"status": "ok", "detail": "App 'carrier-test'; 1 installation(s) on GitHub", "app_slug": "carrier-test"})
    );
    hub.api.on("GET /app", 401, json!({}));
    let status = json!(hub.github.test_connection().await);
    assert_eq!(status["status"], "unavailable");
    assert!(status["detail"].as_str().unwrap().contains("JWT"));
    let blank = Hub::blank(Default::default()).await;
    assert_eq!(json!(blank.github.status().await)["status"], "not_configured");
}

#[tokio::test]
async fn tokens_are_narrowed_cached_and_replaced() {
    let hub = Hub::start().await;
    let mint = "POST /app/installations/42/access_tokens";
    let repositories = ["acme/api".to_owned()];
    let write = Permissions::from([("contents".to_owned(), "write".to_owned())]);
    for _ in 0..2 {
        assert_eq!(hub.github.installation_token(&repositories, &write).await.unwrap(), "ghs_inst42");
    }
    let bodies = hub.api.bodies(mint).await;
    assert_eq!(bodies, [json!({"repositories": ["api"], "permissions": {"contents": "write"}})]);
    assert!(!carrier_net::mask::mask_text("x ghs_inst42 y").contains("ghs_inst42"));
    hub.github.invalidate_token(&repositories, &write).await.unwrap();
    hub.github.installation_token(&repositories, &write).await.unwrap();
    assert_eq!(hub.api.bodies(mint).await.len(), 2);
    // Another key is another token source.
    hub.api.on("POST /kms/github-app/2:asymmetricSign", 200, json!({"signature": "c2ln"}));
    let other = GitHubSettingsRequest { kms_key_version: Some("kms/github-app/2".into()), ..Default::default() };
    hub.github.save(&other, None).await.unwrap();
    hub.github.installation_token(&repositories, &write).await.unwrap();
    assert_eq!(hub.api.bodies(mint).await.len(), 3);
    hub.github.delete().await.unwrap();
    assert!(!hub.github.can_mint_tokens().await);
    assert!(message(hub.github.installation_token(&[], &write).await).contains("not configured"));
}

#[tokio::test]
async fn the_installation_is_chosen_by_owner_and_never_guessed() {
    let hub = Hub::start().await;
    hub.connect(43, "Other-Org", &["other-org/x"]).await;
    let token = |repositories: &[&str]| {
        let repositories: Vec<_> = repositories.iter().map(|r| (*r).to_owned()).collect();
        let github = hub.github.clone();
        async move { github.installation_token(&repositories, &Permissions::new()).await }
    };
    assert_eq!(token(&["other-org/x"]).await.unwrap(), "ghs_inst43");
    assert_eq!(token(&["ACME/api", "web"]).await.unwrap(), "ghs_inst42");
    assert!(message(token(&["acme/api", "other-org/x"]).await).contains("several owners"));
    assert!(message(token(&["stranger/repo"]).await).contains("'stranger' is connected"));
    assert!(message(token(&[]).await).contains("2 GitHub App installations"));
    hub.suspend(43).await;
    assert!(message(token(&["other-org/x"]).await).contains("suspended"));
    assert_eq!(token(&[]).await.unwrap(), "ghs_inst42");
    hub.github.remove_installation(42).await.unwrap();
    assert!(message(token(&[]).await).contains("no GitHub App installation is connected"));
}

#[tokio::test]
async fn a_deployment_app_has_its_own_default_installation() {
    let hub = Hub::blank(deployment()).await;
    let api = ["acme/api".to_owned()];
    let token = |repositories: Vec<String>| {
        let github = hub.github.clone();
        async move { github.installation_token(&repositories, &Permissions::new()).await.unwrap() }
    };
    assert!(hub.github.can_mint_tokens().await);
    assert_eq!(token(vec![]).await, "ghs_inst456");
    assert_eq!(token(api.to_vec()).await, "ghs_inst456");
    hub.connect(42, "acme", &[]).await;
    assert_eq!(token(api.to_vec()).await, "ghs_inst42");
    hub.github.save(&hub.app(), None).await.unwrap();
    assert_eq!(token(vec![]).await, "ghs_inst42");
}

#[tokio::test]
async fn a_refused_token_is_replaced_once() {
    let hub = Hub::start().await;
    let pull = "GET /repos/acme/api/pulls/7";
    hub.api.on(pull, 401, json!({"message": "Bad credentials"})).then(pull, 200, json!({"number": 7}));
    let client = hub.github.client(42).await.unwrap();
    let repo = crate::github::Repo::parse("acme/api").unwrap();
    assert_eq!(client.pull(&repo, 7).await.unwrap()["number"], 7);
    assert_eq!(hub.api.calls("POST /app/installations/42").await.len(), 2);
}

#[tokio::test]
async fn webhooks_keep_known_installations_in_sync() {
    let hub = Hub::start().await;
    let sync = |event: &'static str, changes: Value| {
        let mut payload = json!({"installation": installation()});
        payload.as_object_mut().unwrap().extend(changes.as_object().cloned().unwrap());
        let github = hub.github.clone();
        async move { github.sync_installation(event, &payload).await.unwrap() }
    };
    let details = || async { hub.github.installation(42).await.unwrap().unwrap().details };
    sync("installation_repositories", json!({"action": "added", "repositories_added": [{"full_name": "acme/web"}]}))
        .await;
    assert_eq!(details().await.repositories, ["acme/api", "acme/web"]);
    let removed = json!({"action": "removed", "repositories_removed": [{"full_name": "acme/api"}]});
    sync("installation_repositories", removed).await;
    assert_eq!(details().await.repositories, ["acme/web"]);
    let mut suspended = installation();
    suspended["suspended_at"] = json!("2026-12-16T00:00:00Z");
    sync("installation", json!({"action": "suspend", "installation": suspended})).await;
    assert!(details().await.suspended);
    sync("installation", json!({"action": "unsuspend"})).await;
    assert!(!details().await.suspended);
    let stranger = json!({"action": "created", "installation": {"id": 77, "account": {"login": "x"}}});
    assert_eq!(sync("installation", stranger).await, "unknown_installation");
    assert!(hub.github.installation(77).await.unwrap().is_none());
    assert_eq!(sync("installation", json!({"action": "deleted"})).await, "deleted");
    assert!(hub.github.installations().await.unwrap().is_empty());
}

#[tokio::test]
async fn the_policy_page() {
    let hub = Hub::start().await;
    let rules =
        json!([{"name": "i", "events": ["issues"], "labels": ["carrier"], "action": "workflow", "workflow_id": "w"}]);
    hub.policy(json!({"rules": rules, "known_events": ["x"], "editable": true})).await;
    let view = json!(hub.github.describe_policy().await.unwrap());
    assert_eq!(view["rules"][0]["labels"], json!(["carrier"]));
    assert_eq!((&view["editable"], &view["rules"][0]["dedupe"]), (&json!(true), &json!("")));
    assert!(view["known_events"].as_array().unwrap().contains(&json!("issue_comment")));
    // A stored policy that is not valid any more routes nothing.
    hub.settings
        .0
        .lock()
        .unwrap()
        .get_mut("github_policy")
        .unwrap()
        .fields
        .insert("rules".into(), json!([{"name": ""}]));
    assert!(hub.github.policy().await.unwrap().rules.is_empty());
}

#[tokio::test]
async fn a_refused_token_names_the_repositories_without_access() {
    let hub = Hub::start().await;
    let mint = "POST /app/installations/42/access_tokens";
    hub.api.on(mint, 422, json!({"message": "There is at least one repository that does not exist"}));
    let answers = [("api", 200, json!({"id": 42})), ("gone", 404, json!({})), ("moved", 301, json!({}))];
    for (name, status, answer) in answers {
        hub.api.on(&format!("GET /repos/acme/{name}/installation"), status, answer);
    }
    hub.api.on("GET /repos/acme/elsewhere/installation", 200, json!({"id": 43}));
    hub.api.on("GET /repos/acme/unknown/installation", 500, json!({}));
    let all = ["api", "gone", "moved", "elsewhere", "unknown"].map(|name| format!("acme/{name}"));
    let refused = message(hub.github.installation_token(&all, &Permissions::new()).await);
    assert!(refused.contains("no access to acme/elsewhere, acme/gone, acme/moved:"), "{refused}");

    // Nothing to name: the status is all there is to say.
    let refused = message(hub.github.installation_token(&all[..1], &Permissions::new()).await);
    assert!(refused.contains("HTTP 422"), "{refused}");
    // Other refusals are not about the repositories.
    hub.api.on(mint, 403, json!({}));
    let refused = message(hub.github.installation_token(&all[1..2], &Permissions::new()).await);
    assert!(refused.contains("HTTP 403"), "{refused}");
}

#[tokio::test]
async fn an_agents_token_reaches_workflow_files_only_when_told_to() {
    let hub = Hub::start().await;
    let mint = "POST /app/installations/42/access_tokens";
    let minted = |permissions: Value| json!({"token": "ghs_inst42", "permissions": permissions});
    hub.api.on(mint, 201, minted(json!({"contents": "write", "metadata": "read", "workflows": "write"})));
    let repositories = ["acme/api".to_owned()];
    hub.github.installation_token(&repositories, &Permissions::new()).await.unwrap();
    let without = json!({"contents": "write", "metadata": "read"});
    let bodies = hub.api.bodies(mint).await;
    assert_eq!(
        bodies,
        [json!({"repositories": ["api"]}), json!({"repositories": ["api"], "permissions": without.clone()})]
    );
    // Named, it is given. Carrier itself has everything.
    let named = Permissions::from([("workflows".to_owned(), "write".to_owned())]);
    hub.github.installation_token(&repositories, &named).await.unwrap();
    hub.github.client(42).await.unwrap().token().await.unwrap();
    let bodies = hub.api.bodies(mint).await;
    assert_eq!(bodies[2..], [json!({"repositories": ["api"], "permissions": {"workflows": "write"}}), json!({})]);

    let hub = Hub::start().await;
    hub.api.on(mint, 201, minted(json!({"workflows": "write"})));
    let refused = hub.github.installation_token(&repositories, &Permissions::new()).await;
    assert!(message(refused).contains("no permission an agent may use"));
}

/// Whoever may write there can start a deployment.
#[tokio::test]
async fn an_agent_only_reads_github_actions_unless_told_otherwise() {
    let hub = Hub::start().await;
    let mint = "POST /app/installations/42/access_tokens";
    let granted = json!({"actions": "write", "contents": "write"});
    hub.api.on(mint, 201, json!({"token": "ghs_inst42", "permissions": granted}));
    let repositories = ["acme/api".to_owned()];
    hub.github.installation_token(&repositories, &Permissions::new()).await.unwrap();
    let named = Permissions::from([("actions".to_owned(), "write".to_owned())]);
    hub.github.installation_token(&repositories, &named).await.unwrap();
    let asked: Vec<Value> = hub.api.bodies(mint).await.iter().map(|body| body["permissions"].clone()).collect();
    let lowered = json!({"actions": "read", "contents": "write"});
    assert_eq!(asked, [Value::Null, lowered, json!({"actions": "write"})]);
}

fn policy_with(names: &[&str]) -> Value {
    let rule = |name: &&str| json!({"name": name, "events": ["push"], "action": "workflow", "workflow_id": "w"});
    json!({"rules": names.iter().map(rule).collect::<Vec<_>>()})
}

fn names_in(view: &Value) -> Vec<&str> {
    view["rules"].as_array().unwrap().iter().map(|rule| rule["name"].as_str().unwrap()).collect()
}

#[tokio::test]
async fn a_policy_somebody_changed_since_is_not_replaced() {
    let hub = Hub::start().await;
    let look = || async { json!(hub.github.describe_policy().await.unwrap()) };
    let save = |names: &'static [&str], revision: Value| {
        let body = with(policy_with(names), json!({"revision": revision}));
        let github = hub.github.clone();
        async move { github.save_policy(body.as_object().unwrap(), None).await }
    };
    // Nothing is stored yet, and that is a revision, too.
    let first = look().await["revision"].clone();
    save(&["a"], first.clone()).await.unwrap();
    assert!(matches!(save(&["b"], first).await, Err(Error::Conflict(why)) if why.contains("load it again")));
    let stored = look().await;
    assert_eq!(names_in(&stored), ["a"]);
    save(&["a", "b"], stored["revision"].clone()).await.unwrap();
    // Clients that do not know about it replace what is there, as ever.
    save(&["c"], Value::Null).await.unwrap();
    assert!(matches!(save(&["a"], stored["revision"].clone()).await, Err(Error::Conflict(_))));
    assert!(matches!(save(&["a"], json!(1)).await, Err(Error::Invalid(_))));
    assert_eq!(names_in(&look().await), ["c"]);
}

#[tokio::test]
async fn a_rule_stored_at_the_same_moment_is_not_lost() {
    let hub = Hub::start().await;
    hub.policy(policy_with(&["a"])).await;
    let theirs = policy_with(&["a", "theirs"]).as_object().cloned().unwrap();
    *hub.settings.1.lock().unwrap() = Some(Box::new(move |stored| {
        stored.get_mut("github_policy").unwrap().fields = theirs;
    }));
    let add = |mut policy: GitHubPolicy| {
        let rule = GitHubPolicy::parse(policy_with(&["ours"]))?.rules.remove(0);
        policy.rules.push(rule);
        let count = policy.rules.len();
        Ok((policy, count))
    };
    assert_eq!(hub.github.change_policy(None, add).await.unwrap(), 3);
    assert_eq!(names_in(&json!(hub.github.describe_policy().await.unwrap())), ["a", "theirs", "ours"]);
}
