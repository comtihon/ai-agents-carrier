//! A GitHub that answers from a script, and an App connected to it.

use std::sync::Arc;

use carrier_core::{json, Value};
use carrier_net::gcp::GcpClient;
use carrier_steps::Effects;

use super::installations::Details;
use super::router::{Decision, Outcome, Router, RouterConfig};
use super::settings::{GitHub, GitHubDeployment, GitHubDeps, GitHubSettingsRequest};
use super::sweep::WaitChecksJob;
use super::{GitHubInstallation, ReconcileJob};
use crate::shared::secrets::SecretInput;
use crate::shared::settings::IntegrationDoc;
use crate::testing::{clients, vault, Api, FixedToken, MemoryKv, MemoryRepo, Starter};

pub const KEY_VERSION: &str = "kms/github-app/1";
pub const WEBHOOK_SECRET: &str = "gh-webhook-secret-value";
pub const REPO: &str = "/repos/acme/api";

pub struct Hub {
    pub api: Api,
    pub settings: Arc<MemoryRepo<IntegrationDoc>>,
    pub github: Arc<GitHub>,
    pub starter: Arc<Starter>,
    pub router: Arc<Router>,
    pub effects: Effects,
}

pub fn pull() -> Value {
    json!({
        "number": 7, "title": "Bump httpx from 0.28.0 to 0.28.1", "state": "open", "draft": false, "merged": false,
        "mergeable": true, "html_url": "https://github.com/acme/api/pull/7", "user": {"login": "dependabot[bot]"},
        "base": {"ref": "staging"}, "head": {"ref": "dependabot/uv/httpx-0.28.1", "sha": "abc123"},
        "labels": [{"name": "dependencies"}],
    })
}

/// `base` with the keys of `changes` replaced.
pub fn with(mut base: Value, changes: Value) -> Value {
    for (key, value) in changes.as_object().unwrap() {
        base[key] = value.clone();
    }
    base
}

/// A finished check of App `github-actions`.
pub fn check(name: &str, conclusion: &str) -> Value {
    json!({"name": name, "status": "completed", "conclusion": conclusion, "app": {"slug": "github-actions"}})
}

pub fn running(name: &str) -> Value {
    json!({"name": name, "status": "in_progress", "conclusion": null, "app": {"slug": "github-actions"}})
}

impl Hub {
    /// An integration nobody has configured.
    pub async fn blank(deployment: GitHubDeployment) -> Self {
        let api = Api::start().await;
        let settings = Arc::new(MemoryRepo::default());
        let gcp = GcpClient::new(clients().trusted, Arc::new(FixedToken)).with_endpoints(&api.url(), &api.url());
        let github = Arc::new(GitHub::new(
            GitHubDeployment { api_url: api.url(), web_url: api.url(), ..deployment },
            GitHubDeps {
                settings: Some(settings.clone()),
                installations: Arc::new(MemoryRepo::<GitHubInstallation>::default()),
                claims: Arc::new(MemoryKv::default()),
                vault: vault(&["127.0.0.1"]),
                clients: clients(),
                gcp: Some(gcp),
            },
        ));
        let starter = Arc::new(Starter::default());
        let router = Router::new(github.clone(), starter.runs.clone(), starter.clone(), RouterConfig::default());
        api.on("POST /kms/github-app/1:asymmetricSign", 200, json!({"signature": "c2ln"}))
            .on("GET /app", 200, json!({"slug": "carrier-test", "name": "carrier test"}))
            .on("GET /app/installations", 200, json!([installation()]))
            .on("GET /app/installations/42", 200, installation())
            .on(
                "GET /installation/repositories",
                200,
                json!({"repositories": [
                {"full_name": "acme/web"}, {"full_name": "acme/api"}]}),
            );
        for id in [42, 43, 456] {
            api.on(
                &format!("POST /app/installations/{id}/access_tokens"),
                201,
                json!({"token": format!("ghs_inst{id}"), "expires_at": "2099-01-01T00:00:00Z"}),
            );
        }
        let effects = Effects::new(Arc::new(MemoryKv::default()));
        Self { api, settings, github, starter, router: Arc::new(router), effects }
    }

    /// An App saved in the UI, installation 42 on `acme` connected, and pull
    /// request 7 with a green check.
    pub async fn start() -> Self {
        let hub = Self::blank(GitHubDeployment::default()).await;
        hub.github.save(&hub.app(), Some("admin@example.com")).await.unwrap();
        hub.connect(42, "acme", &["acme/api"]).await;
        hub.pulls(&[pull()]);
        hub.checks("abc123", json!([check("cloud-build", "success")]));
        hub.api.on(&format!("PUT {REPO}/pulls/7/merge"), 200, json!({"merged": true}));
        hub
    }

    pub fn app(&self) -> GitHubSettingsRequest {
        GitHubSettingsRequest {
            app_id: Some("1234".into()),
            app_slug: Some("carrier-test".into()),
            api_url: Some(self.api.url()),
            web_url: Some(self.api.url()),
            kms_key_version: Some(KEY_VERSION.into()),
            webhook_secret: Some(SecretInput::typed(WEBHOOK_SECRET)),
            ..Default::default()
        }
    }

    pub async fn connect(&self, id: u64, account: &str, repositories: &[&str]) {
        let repositories = repositories.iter().map(|r| (*r).to_owned()).collect();
        let details = Details { account: account.into(), repositories, ..Details::default() };
        self.github.store_installation(id, details).await.unwrap();
    }

    pub async fn suspend(&self, id: u64) {
        let mut details = self.github.installation(id).await.unwrap().unwrap().details;
        details.suspended = true;
        self.github.store_installation(id, details).await.unwrap();
    }

    /// Open pull requests of acme/api, with commits that say nothing.
    pub fn pulls(&self, pulls: &[Value]) {
        self.api.on(&format!("GET {REPO}/pulls"), 200, json!(pulls));
        for pr in pulls {
            self.api.on(&format!("GET {REPO}/pulls/{}", pr["number"]), 200, pr.clone());
            self.commit(pr["head"]["sha"].as_str().unwrap(), "Bump something");
        }
    }

    pub fn commit(&self, sha: &str, message: &str) {
        self.api.on(&format!("GET {REPO}/commits/{sha}"), 200, json!({"commit": {"message": message}}));
    }

    /// The check runs of a commit without commit statuses.
    pub fn checks(&self, sha: &str, runs: Value) {
        self.api.on(&format!("GET {REPO}/commits/{sha}/check-runs"), 200, json!({"check_runs": runs}));
        self.status(sha, json!({"state": "pending", "total_count": 0, "statuses": []}));
    }

    pub fn status(&self, sha: &str, status: Value) {
        self.api.on(&format!("GET {REPO}/commits/{sha}/status"), 200, status);
    }

    pub async fn policy(&self, policy: Value) {
        self.github.save_policy(policy.as_object().unwrap(), None).await.unwrap();
    }

    /// Receive and route a delivery in the foreground.
    pub async fn deliver(&self, event: &str, delivery: &str, payload: &Value) -> Vec<Outcome> {
        match self.router.receive(event, Some(delivery), payload).await.unwrap() {
            Decision::Route { installation, events } => self.router.route(installation, events).await.unwrap(),
            Decision::Answer(answer) => panic!("not routed: {answer:?}"),
        }
    }

    /// Workflows started so far.
    pub fn started(&self) -> Vec<String> {
        self.starter.requests().into_iter().map(|r| r.workflow_id).collect()
    }

    pub async fn merges(&self) -> Vec<Value> {
        self.api.bodies(&format!("PUT {REPO}/pulls/7/merge")).await
    }

    pub fn sweeper(&self) -> WaitChecksJob {
        WaitChecksJob::new(self.router.clone())
    }

    pub fn reconciler(&self) -> ReconcileJob {
        ReconcileJob::new(self.router.clone())
    }
}

pub fn installation() -> Value {
    json!({
        "id": 42, "account": {"login": "acme", "type": "Organization"}, "repository_selection": "selected",
        "html_url": "https://github.com/organizations/acme/settings/installations/42",
    })
}
