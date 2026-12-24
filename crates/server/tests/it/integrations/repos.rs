//! Items that live in a git repository on this disk.

use std::path::Path;
use std::process::Command;

use carrier_auth::access::ScopeRequest;
use carrier_core::model::{Caller, Visibility};
use carrier_core::ports::Repository;
use carrier_core::{json, Value};
use carrier_integrations::repos::DefinitionRepo;
use carrier_server::app::Foundation;
use carrier_server::plugins::integrations::Endpoints;
use tempfile::TempDir;

use super::{api, deliver, hex_hmac, plugins};
use crate::access::{Guarded, ADMINS_WRITE};
use crate::support::Api;

fn git(directory: &Path, arguments: &[&str]) -> String {
    let output = Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com", "-c", "core.autocrlf=false"])
        .args(arguments)
        .current_dir(directory)
        .env("GIT_CONFIG_GLOBAL", if cfg!(windows) { "nul" } else { "/dev/null" })
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .unwrap();
    assert!(output.status.success(), "{arguments:?}: {}", String::from_utf8_lossy(&output.stderr));
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

const SECRET: &str = "sk-unit-test-repo-hook";

/// A repository with one agent and one workflow, connected for writing.
async fn synced() -> (Api, TempDir) {
    let (foundation, dir) = connected(Foundation::memory(&[("WEBHOOK_SECRET", SECRET)]).unwrap()).await;
    let api = Api::from(foundation, plugins(Endpoints::default())).await;
    api.post("/api/v1/definition-repos/market/sync", json!({})).await.expect(200);
    (api, dir)
}

async fn connected(foundation: Foundation) -> (Foundation, TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let work = dir.path().join("work");
    git(dir.path(), &["init", "-q", "--bare", "-b", "main", "origin.git"]);
    git(dir.path(), &["init", "-q", "-b", "main", "work"]);
    for (path, item) in [
        ("agents/reviewer.yaml", json!({ "id": "reviewer", "name": "Reviewer" })),
        ("workflows/release.yaml", super::gated("release", None)),
    ] {
        let file = work.join(path);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, item.to_string()).unwrap();
    }
    git(&work, &["add", "-A"]);
    git(&work, &["commit", "-qm", "first"]);
    git(&work, &["push", "-q", "../origin.git", "HEAD:main"]);

    // The API takes no file URL, so this one is connected behind its back.
    let url = url::Url::from_file_path(dir.path().join("origin.git")).unwrap().to_string();
    let repo = json!({ "id": "market", "name": "Market", "url": url, "mode": "read_write", "enabled": true });
    let repo: DefinitionRepo = serde_json::from_value(repo).unwrap();
    let repos: std::sync::Arc<dyn Repository<DefinitionRepo>> = foundation.store.repository();
    repos.put(&repo).await.unwrap();
    (foundation, dir)
}

fn head(dir: &TempDir) -> String {
    git(&dir.path().join("origin.git"), &["rev-parse", "main"])
}

fn commit(item: &Value) -> &str {
    item["source"]["commit"].as_str().unwrap_or_else(|| panic!("no commit: {item}"))
}

#[tokio::test]
async fn a_change_is_pushed_and_the_item_names_the_new_commit() {
    let (api, dir) = synced().await;
    let first = head(&dir);
    for (path, body) in [
        ("/api/v1/agents/reviewer", json!({ "id": "reviewer", "name": "Changed here" })),
        ("/api/v1/workflows/release", {
            let mut workflow = super::gated("release", None);
            workflow["name"] = json!("Changed here");
            workflow
        }),
    ] {
        let before = head(&dir);
        api.call("PUT", path, Some(&body)).await.expect(200);
        let after = head(&dir);
        assert_ne!(before, after, "{path} was not pushed");
        let stored = api.get(path).await.expect(200);
        assert_eq!((commit(&stored), &stored["name"]), (after.as_str(), &json!("Changed here")), "{path}");
        // A second change goes on from the first.
        let mut again = body.clone();
        again["name"] = json!("Changed again");
        api.call("PUT", path, Some(&again)).await.expect(200);
        assert_eq!(commit(&api.get(path).await.expect(200)), head(&dir));
    }
    assert_eq!(api.call("DELETE", "/api/v1/agents/reviewer", None).await.status.as_u16(), 204);
    let files = git(&dir.path().join("origin.git"), &["ls-tree", "-r", "--name-only", "main"]);
    assert_eq!(files, "workflows/release.yaml");
    assert_ne!(first, head(&dir));
}

/// The release workflow is for everyone, the one it is to call is not.
#[tokio::test]
async fn a_forbidden_reference_reaches_neither_the_repository_nor_the_database() {
    let (foundation, dir) = connected(Guarded::foundation(&ADMINS_WRITE)).await;
    let guarded = Guarded::on(foundation, plugins(Endpoints::default())).await;
    let (ann, root) = (guarded.token("ann", "WRITER"), guarded.token("root", "ADMIN"));
    guarded.call(Some(&root), "POST", "/api/v1/definition-repos/market/sync", json!({})).await.expect(200);
    let api = &guarded.api;
    let hidden = serde_json::from_value(json!({
        "id": "hidden", "name": "Hidden", "owner_id": "bob", "visibility": "private", "steps": [],
    }));
    api.app.services.workflows.create(&Caller::System, hidden.unwrap(), &private()).await.unwrap();
    let path = "/api/v1/workflows/release";
    let before = head(&dir);
    let stored = guarded.call(Some(&ann), "GET", path, json!({})).await.expect(200);
    let call = json!({ "id": "c", "type": "workflow", "workflow_id": "hidden" });
    let refused = guarded.call(Some(&ann), "PUT", path, super::gated("release", Some(call))).await.expect(422);
    assert!(refused.to_string().contains("'hidden' not found"), "{refused}");
    assert_eq!(head(&dir), before);
    assert_eq!(guarded.call(Some(&ann), "GET", path, json!({})).await.expect(200), stored);
    // Without the reference it goes through.
    let mut allowed = super::gated("release", None);
    allowed["name"] = json!("Changed");
    guarded.call(Some(&ann), "PUT", path, allowed).await.expect(200);
    assert_ne!(head(&dir), before);
}

fn private() -> ScopeRequest {
    ScopeRequest { visibility: Some(Visibility::Private), team_id: None }
}

#[tokio::test]
async fn a_client_cannot_say_where_an_item_comes_from() {
    let (api, dir) = synced().await;
    let forged = json!({ "id": "reviewer", "name": "Reviewer", "source": { "repo_id": "evil", "commit": "f00" } });
    api.call("PUT", "/api/v1/agents/reviewer", Some(&forged)).await;
    let stored = api.get("/api/v1/agents/reviewer").await.expect(200);
    assert_eq!((&stored["source"]["repo_id"], commit(&stored)), (&json!("market"), head(&dir).as_str()));
}

#[tokio::test]
async fn a_push_is_announced_with_a_signature() {
    let (api, _dir) = synced().await;
    let path = "/api/v1/webhooks/definition-repos/market";
    let body = json!({ "ref": "refs/heads/main" }).to_string();
    let secret = api.post("/api/v1/definition-repos/market/webhook-secret", json!({})).await.expect(200);
    let secret = secret["webhook_secret"].as_str().unwrap();
    assert_ne!(secret, SECRET);
    let signature = format!("sha256={}", hex_hmac(secret, body.as_bytes()));
    deliver(&api, path, &[("x-hub-signature-256", &signature)], body.clone()).await.expect(202);
    for headers in [vec![], vec![("x-hub-signature-256", "sha256=00")], vec![("x-gitlab-token", "nope")]] {
        let refused = deliver(&api, path, &headers, body.clone()).await.expect(401);
        assert_eq!(refused, json!({ "detail": "invalid webhook signature" }));
    }
    let huge = deliver(&api, path, &[], vec![b' '; (5 << 20) + 1]).await.expect(413);
    assert_eq!(huge, json!({ "detail": "body too large" }));
}

#[tokio::test]
async fn repositories_can_be_switched_off() {
    let on = api(&[]).await;
    assert_eq!(on.get("/api/v1/definition-repos").await.expect(200), json!({ "repos": [] }));
    on.post("/api/v1/definition-repos", json!([1])).await.expect(422);
    let off = api(&[("DEFINITION_REPOS_ENABLED", "false")]).await;
    let refused = off.get("/api/v1/definition-repos").await.expect(404);
    assert_eq!(refused, json!({ "detail": "Definition repositories are not enabled on this carrier" }));
    off.post("/api/v1/agents", json!({ "id": "a", "name": "A" })).await.expect(201);
}
