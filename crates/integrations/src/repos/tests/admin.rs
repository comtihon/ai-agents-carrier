use carrier_core::Error;

use super::*;
use crate::github::fixture::Hub;
use crate::github::{GitHubDeployment, GitHubSettingsRequest};
use crate::shared::signature::sign;

fn input(body: Value) -> RepoInput {
    RepoInput::parse(body).unwrap()
}

#[tokio::test]
async fn secrets_are_stored_protected_and_never_shown() {
    let world = World::new().await;
    let url = "https://github.com/o/r.git";
    let auth = json!({"kind": "token", "username": "bot", "token": {"value": "sk-unit-test-secret"}});
    let body = json!({"id": "priv", "url": url, "enabled": false, "auth": auth});
    let created = world.service.create(&admin(), input(body)).await.unwrap();
    let secret = created.webhook_secret.unwrap();
    let stored = world.repos.get("priv").await.unwrap().unwrap();
    let token = stored.auth.token.clone().unwrap();
    assert!(token.stored.secret_enc.starts_with("kms1:"));
    let shown = json!(world.service.get(&admin(), "priv").await.unwrap());
    for hidden in ["sk-unit-test-secret", &secret, &token.stored.secret_enc] {
        assert!(!shown.to_string().contains(hidden), "{hidden}");
    }
    assert_eq!(
        shown["auth"],
        json!({"kind": "token", "username": "bot", "known_hosts": null, "token_set": true,
               "token_kind": "encrypted", "private_key_set": false, "private_key_kind": null})
    );
    assert_eq!(shown["webhook_url"], "/api/v1/webhooks/definition-repos/priv");
    assert_eq!(shown["webhook_secret_set"], true);

    // An update that leaves the token out keeps it.
    let keep = |url: &str| input(json!({"url": url, "name": "renamed", "auth": {"kind": "token", "username": "bot"}}));
    let updated = world.service.change(&admin(), "priv", keep(url)).await.unwrap();
    assert_eq!((updated.name.as_str(), updated.auth.token), ("renamed", Some(token)));
    // Its ciphertext is bound to the host.
    let error = world.service.change(&admin(), "priv", keep("https://gitlab.com/o/r.git")).await.unwrap_err();
    assert!(
        matches!(&error, Error::Invalid(why) if why.contains("the host changed: enter the token again")),
        "{error}"
    );
}

#[tokio::test]
async fn references_and_config_values_go_only_to_their_hosts() {
    let mut vault = vault(&["github.com"]);
    let mut bindings = (*vault.bindings).clone();
    bindings.insert("GIT_TOKEN".into(), vec!["github.com".into()]);
    bindings.insert("OTHER_TOKEN".into(), vec!["github.com".into()]);
    vault.bindings = Arc::new(bindings);
    let world = World::with(vault, None).await;
    let body = |url: &str, token: Value| {
        let auth = json!({"kind": "token", "token": token});
        input(json!({"id": "x", "url": url, "enabled": false, "auth": auth}))
    };
    let (github, evil) = ("https://github.com/o/r.git", "https://evil.example/r.git");
    for (url, token, expected) in [
        (evil, json!({"secret_ref": "ref-1"}), "may only be sent to github.com"),
        (evil, json!({"from_config": "GIT_TOKEN"}), "may only be sent to github.com"),
        (github, json!({"from_config": "OTHER_TOKEN"}), "'OTHER_TOKEN' is not set"),
        (github, json!({"value": "a", "from_config": "GIT_TOKEN"}), "exactly one of"),
        (github, json!({}), "exactly one of"),
        (github, Value::Null, "token is required"),
    ] {
        let error = world.service.add(&admin(), body(url, token)).await.unwrap_err();
        assert!(matches!(&error, Error::Invalid(why) if why.contains(expected)), "{expected}: {error}");
    }
    world.service.add(&admin(), body(github, json!({"from_config": "GIT_TOKEN"}))).await.unwrap();
    let repo = world.repos.get("x").await.unwrap().unwrap();
    assert_eq!(json!(repo.auth.token), json!({"from_config": "GIT_TOKEN"}));
    let credentials = world.service.secrets.credentials(&repo).await.unwrap();
    let super::super::git::Credentials::Token { token, .. } = credentials else { panic!("no token") };
    assert_eq!(token, "from-config");
    // Nor by moving the repository afterwards.
    let moved = world.service.change(&admin(), "x", body(evil, Value::Null)).await.unwrap_err();
    assert!(moved.to_string().contains("may only be sent to github.com"), "{moved}");
}

#[tokio::test]
async fn the_github_app_needs_no_secret_and_gets_a_token_for_one_repository() {
    let hub = Hub::blank(GitHubDeployment { web_url: "https://github.com".into(), ..Default::default() }).await;
    hub.github.save(&GitHubSettingsRequest { web_url: None, ..hub.app() }, None).await.unwrap();
    hub.connect(42, "o", &["o/r"]).await;
    let world = World::build(vault(&["github.com"]), None, Some(Arc::clone(&hub.github))).await;
    let body = |url: &str, more: Value| {
        let mut body = json!({"id": "x", "url": url, "enabled": false, "auth": {"kind": "github_app"}});
        body.as_object_mut().unwrap().extend(crate::testing::object(more));
        input(body)
    };
    let url = "https://github.com/o/r.git";
    for (url, expected) in [("https://gitlab.com/o/r.git", "only works for"), ("git@github.com:o/r.git", "https://")] {
        let error = world.service.add(&admin(), body(url, json!({}))).await.unwrap_err();
        assert!(matches!(&error, Error::Invalid(why) if why.contains(expected)), "{expected}: {error}");
    }
    let mint = "POST /app/installations/42/access_tokens";
    for (truth, level) in [("git", "read"), ("carrier", "write")] {
        let settings = body(url, json!({"source_of_truth": truth}));
        if level == "read" {
            world.service.add(&admin(), settings).await.unwrap();
        } else {
            world.service.change(&admin(), "x", settings).await.unwrap();
        }
        let repo = world.repos.get("x").await.unwrap().unwrap();
        assert_eq!((&repo.auth.token, &repo.auth.private_key), (&None, &None));
        let credentials = world.service.secrets.credentials(&repo).await.unwrap();
        let super::super::git::Credentials::Token { token, username } = credentials else { panic!("no token") };
        assert_eq!((token.as_str(), username), ("ghs_inst42", None));
        let asked = hub.api.bodies(mint).await.pop().unwrap();
        assert_eq!(asked, json!({"repositories": ["r"], "permissions": {"contents": level}}));
    }
    // Moving it elsewhere is checked anew, and without GitHub it is refused.
    world.service.change(&admin(), "x", body("https://evil.example/o/r.git", json!({}))).await.unwrap_err();
    let without = World::new().await.service.add(&admin(), body(url, json!({}))).await.unwrap_err();
    assert!(without.to_string().contains("no GitHub integration"), "{without}");
}

#[tokio::test]
async fn invalid_settings() {
    let world = World::new().await;
    let github = "https://github.com/o/r.git";
    for (body, expected) in [
        (json!({"url": "git@github.com:o/r.git"}), "SSH authentication"),
        (
            json!({"url": "git@github.com:o/r.git", "auth": {"kind": "ssh", "private_key": {"value": "k"}}}),
            "known_hosts",
        ),
        (json!({"url": "git@github.com:o/r.git", "auth": {"kind": "token", "token": {"value": "k"}}}), "https://"),
        (json!({"url": github, "visibility": "team"}), "team_id"),
        (json!({"url": github, "visibility": "team", "team_id": "t9"}), "team 't9' not found"),
        (json!({"url": github, "mode": "read_write", "ref": "a".repeat(40)}), "branch"),
        (json!({"url": github, "path": "../etc"}), "path"),
        (json!({"url": github, "poll_interval_s": 5}), "poll_interval_s"),
        (json!({"url": github, "name": "x".repeat(121)}), "name"),
        (json!({"url": github, "id": "Not a slug"}), "id: "),
        (json!({"url": github, "id": ""}), "id is required"),
        (json!({}), "URL is empty"),
    ] {
        let body = if body.get("id").is_some() { body } else { with(body, "id", json!("x")) };
        let error = world.service.add(&admin(), input(body.clone())).await.unwrap_err();
        assert!(matches!(&error, Error::Invalid(why) if why.contains(expected)), "{body}: {error}");
    }
    assert!(matches!(RepoInput::parse(json!([])), Err(Error::Invalid(_))));
    assert!(matches!(RepoInput::parse(json!({"mode": "write"})), Err(Error::Invalid(_))));
    let private = input(json!({"id": "x", "url": github, "visibility": "private"}));
    let anonymous = world.service.add(&Caller::System, private.clone()).await.unwrap_err();
    assert!(anonymous.to_string().contains("needs owner_id"));
    let (repo, _) = world.service.add(&admin(), private.clone()).await.unwrap();
    assert_eq!((repo.owner_id.as_deref(), repo.owner_name.as_deref()), (Some("u-admin"), Some("Ada Admin")));
    let twice = world.service.add(&admin(), private).await.unwrap_err();
    assert_eq!(twice, Error::Conflict("definition repository 'x' already exists".into()));
}

#[tokio::test]
async fn only_super_admins() {
    let world = World::new().await;
    let someone = user("u1", "User", false);
    let service = &world.service;
    let settings = || input(json!({"id": "x", "url": "https://github.com/o/r.git"}));
    let refused = [
        service.list(&someone).await.err(),
        service.get(&someone, "x").await.err(),
        service.create(&someone, settings()).await.err(),
        service.update(&someone, "x", settings()).await.err(),
        service.sync_now(&someone, "x").await.err(),
        service.rotate_webhook_secret(&someone, "x").await.err(),
        service.delete(&someone, "x", true).await.err(),
    ];
    for error in refused {
        assert!(matches!(error, Some(Error::Forbidden(_))), "{error:?}");
    }
    assert!(service.list(&admin()).await.unwrap().is_empty());
    assert!(matches!(service.get(&admin(), "x").await, Err(Error::NotFound(_))));
}

fn signed(secret: &str, body: &[u8]) -> WebhookProof {
    let signature_256 = Some(format!("sha256={}", sign(secret, body)));
    WebhookProof { signature_256, ..WebhookProof::default() }
}

#[test]
fn a_push_notification_proves_its_secret() {
    let body = br#"{"ref":"refs/heads/main"}"#;
    let gitlab = |token: &str| WebhookProof { gitlab_token: Some(token.into()), ..WebhookProof::default() };
    assert!(signed("s3cret", body).proves("s3cret", body));
    assert!(gitlab("s3cret").proves("s3cret", body));
    assert!(!signed("s3cret", body).proves("s3cret", b"other"));
    assert!(!gitlab("wrong").proves("s3cret", body));
    assert!(!WebhookProof::default().proves("s3cret", body));
}

#[tokio::test]
async fn webhooks_are_verified_and_limited() {
    // With a KMS key, and with only the deployment's secret to derive from.
    let without_key = Vault { kms_key: None, ..vault(&[]) };
    for (vault, derived) in [(vault(&[]), false), (without_key, true)] {
        let world = World::with(vault, Some("unit-test-webhook-secret")).await;
        let url = "https://github.com/o/r.git";
        let (repo, secret) = world.service.add(&admin(), input(json!({"id": "hooked", "url": url}))).await.unwrap();
        let secret = secret.unwrap();
        assert_eq!(!repo.webhook_secret.unwrap().derived.is_empty(), derived);
        let verify = |id: &'static str, proof: WebhookProof| {
            let service = Arc::clone(&world.service);
            async move { service.verify_webhook(id, &proof, b"{}").await }
        };
        assert_eq!(verify("hooked", signed(&secret, b"{}")).await, Ok(true));
        // Within ten seconds of the last one.
        assert_eq!(verify("hooked", signed(&secret, b"{}")).await, Ok(false));
        let refused = Err(Error::Unauthorized("invalid webhook signature".into()));
        assert_eq!(verify("hooked", signed("wrong", b"{}")).await, refused);
        assert_eq!(verify("unknown", signed(&secret, b"{}")).await, refused);

        let rotated = world.service.rotate_webhook_secret(&admin(), "hooked").await.unwrap();
        assert_ne!(rotated.webhook_secret, secret);
        assert_eq!(verify("hooked", signed(&secret, b"{}")).await, refused);
        let off = input(json!({"url": url, "enabled": false}));
        world.service.change(&admin(), "hooked", off).await.unwrap();
        let answer = world.service.webhook("hooked", &signed(&rotated.webhook_secret, b"{}"), b"{}").await.unwrap();
        assert_eq!(json!(answer), json!({"accepted": true, "sync": false}));
    }
}

#[tokio::test]
async fn without_any_key_there_are_no_webhooks() {
    let world = World::with(Vault { kms_key: None, ..vault(&[]) }, None).await;
    let body = json!({"id": "x", "url": "https://github.com/o/r.git"});
    let (_, secret) = world.service.add(&admin(), input(body)).await.unwrap();
    assert_eq!(secret, None);
    let error = world.service.rotate_webhook_secret(&admin(), "x").await.unwrap_err();
    assert!(matches!(&error, Error::Conflict(why) if why.contains("WEBHOOK_SECRET")), "{error}");
}

#[tokio::test]
async fn disconnecting_deletes_or_detaches() {
    for keep in [true, false] {
        let (world, origin) = (World::new().await, Origin::new());
        origin.write("agents/reviewer.yaml", &reviewer()).push();
        world.connect(&origin, json!({})).await;
        let deleted = world.service.delete(&admin(), "market", keep).await.unwrap();
        let how = if keep { "detached" } else { "deleted" };
        assert_eq!(json!(deleted), json!({"deleted": "market", "items": [format!("agent:reviewer:{how}")]}));
        assert_eq!(world.agent("reviewer").map(|agent| agent.source), keep.then_some(None));
        assert!(world.repos.get("market").await.unwrap().is_none());
    }
}

#[test]
fn documents_of_earlier_versions_are_read() {
    let stored = json!({
        "id": "market", "url": "https://github.com/o/r.git", "ref": "main",
        "auth": {"kind": "token", "username": null, "token": {"secret_ref": "ref-1"}, "private_key": null, "known_hosts": null},
        "webhook_secret": {"derived": "abc"},
        "status": {"state": "ok", "commit": "c", "synced_at": "2026-01-02T03:04:05Z", "error": null,
                   "counts": {"agents": 1}, "problems": [{"path": "p", "error": "e"}]},
        "runner_keys": [{"name": "dc1", "thumbprint": "t", "runner_id": "rnr-1", "path": "p", "blob": "b"}],
        "sync_lease_until": null, "sync_lease_holder": "x", "webhook_at": null,
    });
    let repo: DefinitionRepo = serde_json::from_value(stored).unwrap();
    assert!(repo.prune && repo.enabled && !repo.trusted);
    assert_eq!((repo.poll_interval_s, repo.title()), (300, "market"));
    assert_eq!(repo.auth.token.unwrap().stored.secret_ref, "ref-1");
    assert_eq!(repo.webhook_secret.unwrap().derived, "abc");
    assert_eq!((repo.status.state, repo.runner_keys[0].runner_id.as_str()), (SyncState::Ok, "rnr-1"));
}
