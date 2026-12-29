//! A repository that takes every change from carrier, whatever way it came.

use std::path::Path;
use std::process::Command;
use std::time::Duration;

use carrier_core::ports::Repository;
use carrier_integrations::repos::DefinitionRepo;
use tempfile::TempDir;

use super::*;
use crate::access::{Guarded, ADMINS_WRITE};

const REPO: &str = "/api/v1/definition-repos/store";

fn git(directory: &Path, arguments: &[&str]) -> Result<String, String> {
    let output = Command::new("git").args(arguments).current_dir(directory).output().unwrap();
    let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).trim().to_owned();
    if output.status.success() {
        Ok(text(&output.stdout))
    } else {
        Err(text(&output.stderr))
    }
}

/// With an empty repository connected in `mode`.
async fn backed_up(mode: &str) -> (Api, TempDir) {
    let foundation = Foundation::memory(&[]).unwrap();
    let dir = tempfile::tempdir().unwrap();
    git(dir.path(), &["init", "-q", "--bare", "-b", "main", "origin.git"]).unwrap();
    let url = url::Url::from_file_path(dir.path().join("origin.git")).unwrap().to_string();
    let repo = json!({ "id": "store", "name": "Store", "url": url, "mode": mode, "enabled": true,
                       "visibility": "public", "trusted": true });
    let repos: Arc<dyn Repository<DefinitionRepo>> = foundation.store.repository();
    repos.put(&serde_json::from_value(repo).unwrap()).await.unwrap();
    (Api::from(foundation, plugins(Endpoints::default())).await, dir)
}

/// The file, once a sync in the background brought it to where `wanted` holds.
async fn file(dir: &TempDir, path: &str, wanted: impl Fn(Option<&str>) -> bool) {
    let origin = dir.path().join("origin.git");
    for _ in 0..500 {
        let shown = git(&origin, &["show", &format!("main:{path}")]).ok();
        if wanted(shown.as_deref()) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("{path}: {:?}", git(&origin, &["log", "--stat", "main"]));
}

fn holds(text: &'static str) -> impl Fn(Option<&str>) -> bool {
    move |shown| shown.is_some_and(|shown| shown.contains(text))
}

#[tokio::test]
async fn changes_over_the_api_reach_the_repository() {
    for mode in ["backup", "both"] {
        let (api, dir) = backed_up(mode).await;
        let public = |mut item: Value| {
            item["visibility"] = json!("public");
            item
        };
        let script = api.post("/api/v1/scripts", public(json!({ "name": "Tidy", "code": "x = 1" }))).await.expect(201);
        assert_eq!(script["id"], "tidy");
        file(&dir, "scripts/tidy.yaml", holds("x = 1")).await;
        api.post("/api/v1/agents", public(json!({ "id": "helper", "name": "Helper" }))).await.expect(201);
        file(&dir, "agents/helper.yaml", holds("Helper")).await;
        api.post("/api/v1/workflows", public(gated("release", None))).await.expect(201);
        file(&dir, "workflows/release.yaml", holds("human_approval")).await;

        let change = json!({ "name": "Tidy", "code": "x = 2" });
        api.call("PUT", "/api/v1/scripts/tidy", Some(&change)).await.expect(200);
        file(&dir, "scripts/tidy.yaml", holds("x = 2")).await;
        api.call("DELETE", "/api/v1/agents/helper", None).await;
        file(&dir, "agents/helper.yaml", |shown| shown.is_none()).await;

        let state = api.get("/api/v1/backup-state?kind=workflow").await.expect(200);
        assert_eq!(state["enabled"], true);
        assert_eq!(state["items"]["workflow"]["release"]["repo_id"], "store", "{state}");
        assert!(state["items"].get("agent").is_none());
    }
}

#[tokio::test]
async fn a_repository_that_is_away_blocks_no_change() {
    for mode in ["backup", "both"] {
        let (api, dir) = backed_up(mode).await;
        std::fs::rename(dir.path().join("origin.git"), dir.path().join("away.git")).unwrap();
        let script = json!({ "name": "Tidy", "code": "x = 1", "visibility": "public" });
        api.post("/api/v1/scripts", script).await.expect(201);
        let synced = api.post(&format!("{REPO}/sync"), json!({})).await.expect(200);
        assert_eq!((&synced["status"]["state"], &synced["status"]["pending"]), (&json!("error"), &json!(1)));
        let state = api.get("/api/v1/backup-state").await.expect(200);
        assert_eq!(state["items"]["script"]["tidy"]["state"], "pending");
        std::fs::rename(dir.path().join("away.git"), dir.path().join("origin.git")).unwrap();
        let synced = api.post(&format!("{REPO}/sync"), json!({})).await.expect(200);
        assert_eq!(
            (&synced["status"]["state"], &synced["source_of_truth"]),
            (
                &json!("ok"),
                &json!(match mode {
                    "backup" => "carrier",
                    _ => "both",
                })
            )
        );
        let state = api.get("/api/v1/backup-state").await.expect(200);
        assert_eq!(state["items"]["script"]["tidy"]["state"], "backed_up");
    }
}

#[tokio::test]
async fn only_super_admins_review_and_restore() {
    let guarded = Guarded::with(&ADMINS_WRITE, plugins(Endpoints::default())).await;
    let ann = guarded.token("ann", "WRITER");
    for (method, path, body) in [
        ("POST", "confirm-deletions", json!({ "items": [] })),
        ("GET", "conflicts/agent/x", json!({})),
        ("POST", "conflicts/agent/x", json!({ "keep": "git" })),
        ("GET", "restore", json!({})),
        ("POST", "restore", json!({ "commit": "c", "items": [] })),
    ] {
        guarded.call(Some(&ann), method, &format!("{REPO}/{path}"), body).await.expect(403);
    }
    guarded.call(Some(&ann), "GET", "/api/v1/backup-state", json!({})).await.expect(200);
}
