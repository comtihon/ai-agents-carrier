//! A GitHub that answers from a script, and an App connected to it.

use std::sync::Arc;

use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use carrier_core::model::WorkflowRef;
use carrier_core::{json, Value};
use carrier_net::gcp::GcpClient;
use carrier_steps::Effects;

use super::installations::Details;
use super::router::{Decision, Outcome, Router, RouterConfig};
use super::settings::{GitHub, GitHubDeployment, GitHubDeps, GitHubSettingsRequest};
use super::sweep::WaitChecksJob;
use super::{AgentAccess, Called, ExtraApp, GitHubInstallation, ReconcileJob, ResolveTool};
use crate::shared::secrets::SecretInput;
use crate::shared::settings::IntegrationDoc;
use crate::testing::{clients, object, vault, Api, FixedToken, MemoryKv, MemoryRepo, Starter};

pub const KEY_VERSION: &str = "kms/github-app/1";
pub const WEBHOOK_SECRET: &str = "gh-webhook-secret-value";
/// A GitHub App besides the main one.
pub const SECOND: &str = "ci-files";
pub const REPO: &str = "/repos/acme/api";
/// The head branch of [`pull`].
pub const BRANCH: &str = "dependabot/uv/httpx-0.28.1";
/// The same in the path of a request.
pub const BRANCH_PATH: &str = "dependabot/uv/httpx%2D0%2E28%2E1";

/// The branch with what upstream has in [`Hub::fork`], in the path of a request.
pub const SYNC_PATH: &str = "carrier/upstream%2Dsync%2Dabc123";

/// Files of a commit: path, mode and content.
pub type Files<'a> = &'a [(&'a str, &'a str, &'a str)];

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
        "base": {"ref": "staging", "repo": {"full_name": "acme/api", "default_branch": "main"}},
        "head": {"ref": BRANCH, "sha": "abc123", "repo": {"full_name": "acme/api"}},
        "labels": [{"name": "dependencies"}],
    })
}

/// acme/api as GitHub shows it: a fork of `parent`, whose number is `id`.
pub fn forked_from(id: u64, parent: &str) -> Value {
    json!({"id": 1, "fork": true, "archived": false, "default_branch": "main",
        "parent": {"id": id, "full_name": parent, "default_branch": "main"}})
}

/// The pull request that brings the fork of [`Hub::fork`] up to date.
pub fn fork_update() -> Value {
    let head = json!({"ref": "carrier/upstream-sync-abc123", "sha": "abc123", "repo": {"full_name": "acme/api"}});
    let user = json!({"login": "carrier-test[bot]"});
    with(pull(), json!({"title": "Merge main of upstream/api", "head": head, "user": user, "labels": []}))
}

/// `base` with the keys of `changes` replaced.
pub fn with(mut base: Value, changes: Value) -> Value {
    for (key, value) in changes.as_object().unwrap() {
        base[key] = value.clone();
    }
    base
}

/// A commit as a pull request lists it, which GitHub made for `login`.
pub fn commit_by(sha: &str, login: &str, parents: &[&str], message: &str) -> Value {
    let parents: Vec<Value> = parents.iter().map(|sha| json!({"sha": sha})).collect();
    json!({"sha": sha, "parents": parents, "author": {"login": login}, "committer": {"login": "web-flow"},
        "commit": {"message": message, "verification": {"verified": true},
            "committer": {"date": "2026-12-29T10:00:00Z"}}})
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
        Self::connected(GitHubDeployment::default()).await
    }

    /// [`Self::start`], and the deployment has the App [`SECOND`], installed on
    /// acme/api as installation 43 with what it needs to change workflows.
    pub async fn with_second_app() -> Self {
        Self::with_named_app(SECOND).await
    }

    pub async fn with_named_app(name: &str) -> Self {
        let second = ExtraApp {
            name: name.into(),
            app_id: "99".into(),
            kms_key_version: KEY_VERSION.into(),
            private_key: String::new(),
        };
        let hub = Self::connected(GitHubDeployment { extra_apps: vec![second], ..Default::default() }).await;
        hub.second_app(json!({"contents": "write", "workflows": "write", "metadata": "read"}));
        hub
    }

    /// The permissions of the App [`SECOND`] on acme/api.
    pub fn second_app(&self, permissions: Value) {
        let installation = json!({"id": 43, "permissions": permissions});
        self.api.on(&format!("GET {REPO}/installation"), 200, installation);
    }

    async fn connected(deployment: GitHubDeployment) -> Self {
        let hub = Self::blank(deployment).await;
        hub.github.save(&hub.app(), Some("admin@example.com")).await.unwrap();
        hub.connect(42, "acme", &["acme/api"]).await;
        hub.pulls(&[pull()]);
        hub.api.on(&format!("GET {REPO}"), 200, json!({"default_branch": "main"}));
        hub.api.on(&format!("GET {REPO}/issues/7/comments"), 200, json!([]));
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

    /// Pull request 7 is `pr` with these commits.
    pub fn commits(&self, pr: Value, commits: &[Value]) {
        let mut pr = with(pr, json!({"commits": commits.len()}));
        pr["head"]["sha"] = commits.last().unwrap()["sha"].clone();
        self.pulls(&[pr]);
        self.api.on(&format!("GET {REPO}/pulls/7/commits"), 200, json!(commits));
    }

    /// The head of pull request 7, on its branch.
    pub fn head(&self, sha: &str, mergeable: Value) {
        let mut pr = with(pull(), json!({"mergeable": mergeable}));
        pr["head"]["sha"] = json!(sha);
        self.api.on(&format!("GET {REPO}/git/ref/heads/{BRANCH_PATH}"), 200, json!({"object": {"sha": sha}}));
        self.pulls(&[pr]);
    }

    /// `staging` is at `tip`, one commit ahead of `last`, where pull request 7
    /// began; its head `abc123` cannot be merged by GitHub. Files of the three.
    pub fn diverged(&self, last: Files<'_>, head: Files<'_>, tip: Files<'_>) {
        self.head("abc123", json!(false));
        self.api
            .on(&format!("GET {REPO}/git/ref/heads/staging"), 200, json!({"object": {"sha": "tip"}}))
            .on(&format!("GET {REPO}/branches/{BRANCH_PATH}"), 200, json!({"protected": false}))
            .on(&format!("POST {REPO}/git/trees"), 201, json!({"sha": "merged-tree"}))
            .on(&format!("POST {REPO}/git/commits"), 201, json!({"sha": "merged"}))
            .on(&format!("PATCH {REPO}/git/refs/heads/{BRANCH_PATH}"), 200, json!({}))
            .on(&format!("PUT {REPO}/pulls/7/update-branch"), 202, json!({}));
        self.compared("tip", "abc123", 1);
        for (commit, files) in [("last", last), ("abc123", head), ("tip", tip)] {
            self.files(commit, files);
        }
    }

    /// What `commit` has.
    pub fn files(&self, commit: &str, files: Files<'_>) {
        let entry = |(path, mode, content): &(&str, &str, &str)| {
            let sha = blob_id(content);
            let blob = json!({"encoding": "base64", "content": STANDARD.encode(latin1(content))});
            self.api.on(&format!("GET {REPO}/git/blobs/{sha}"), 200, blob);
            json!({"path": path, "mode": mode, "type": if *mode == "160000" { "commit" } else { "blob" }, "sha": sha})
        };
        let entries: Vec<Value> = files.iter().map(entry).collect();
        let tree = format!("{commit}tree");
        self.api.on(&format!("GET {REPO}/git/trees/{tree}"), 200, json!({"truncated": false, "tree": entries})).on(
            &format!("GET {REPO}/git/commits/{commit}"),
            200,
            json!({"tree": {"sha": tree}}),
        );
    }

    /// acme/api is a fork of upstream/api, whose `main` is at `abc123`. Both have
    /// changes since `last`; `staging` is what is kept up to date. There is no
    /// pull request yet; the next one is [`fork_update`].
    pub fn fork(&self) {
        let file = |content| [("a", "100644", content)];
        self.diverged(&file("1\n"), &file("2\n"), &file("3\n"));
        let listed = json!({"repositories": [
            {"full_name": "acme/api", "fork": true}, {"full_name": "acme/web", "fork": false},
            {"full_name": "acme/old", "fork": true, "archived": true}]});
        self.api
            .on("GET /installation/repositories", 200, listed)
            .on(&format!("GET {REPO}"), 200, forked_from(2, "upstream/api"))
            .on("GET /repos/upstream/api/git/ref/heads/main", 200, json!({"object": {"sha": "abc123"}}))
            .on(&format!("GET {REPO}/branches/staging"), 200, json!({"protected": false}))
            .on(&format!("GET {REPO}/branches/{SYNC_PATH}"), 200, json!({"protected": false}))
            .on(&format!("GET {REPO}/git/matching-refs/heads/{SYNC_PATH}").replace("abc123", ""), 200, json!([]))
            .on(&format!("POST {REPO}/git/refs"), 201, json!({}))
            .on(&format!("PATCH {REPO}/git/refs/heads/{SYNC_PATH}"), 200, json!({}))
            .on(&format!("PATCH {REPO}/git/refs/heads/staging"), 200, json!({}))
            .on(&format!("POST {REPO}/pulls"), 201, fork_update())
            .on(&format!("PATCH {REPO}/pulls/7"), 200, json!({}));
        self.merged_files(&file("3\n"));
        self.files("merged", &file("3\n"));
        self.api.on(&format!("GET {REPO}/git/ref/heads/{SYNC_PATH}"), 200, json!({"object": {"sha": "abc123"}}));
        self.compared("abc123", "tip", 3);
        // Before anybody merged anything, the branch has all of upstream.
        self.compared("abc123", "abc123", 0);
        self.update(fork_update());
        self.api.on(&format!("GET {REPO}/pulls"), 200, json!([]));
    }

    /// The pull request that updates the fork is open and looks like this.
    pub fn update(&self, pr: Value) {
        self.pulls(&[pr]);
    }

    /// The files GitHub finds in the tree carrier made for a merge.
    pub fn merged_files(&self, files: Files<'_>) {
        let entry = |(path, mode, content): &(&str, &str, &str)| json!({"path": path, "mode": mode, "type": "blob", "sha": blob_id(content)});
        let entries: Vec<Value> = files.iter().map(entry).collect();
        let answer = json!({"truncated": false, "tree": entries});
        self.api.on(&format!("GET {REPO}/git/trees/merged%2Dtree"), 200, answer);
    }

    /// `head` lacks `behind` commits of `base`.
    pub fn compared(&self, base: &str, head: &str, behind: u64) {
        self.compared_since("last", base, head, behind);
    }

    /// The same when `last` is what they have in common.
    pub fn compared_since(&self, last: &str, base: &str, head: &str, behind: u64) {
        let answer = json!({"behind_by": behind, "merge_base_commit": {"sha": last}});
        self.api.on(&format!("GET {REPO}/compare/{base}...{head}"), 200, answer);
    }

    /// Requests that change the repository.
    pub async fn writes(&self) -> Vec<String> {
        let all = self.api.calls("").await;
        all.into_iter().filter(|c| !c.starts_with("GET") && c.contains(REPO)).collect()
    }

    /// The tokens those requests were sent with.
    pub async fn writers(&self) -> Vec<String> {
        let all = self.api.requests().await;
        let writes = all.iter().filter(|r| r.method.as_str() != "GET" && r.url.path().starts_with(REPO));
        writes.map(|r| r.headers["authorization"].to_str().unwrap().replace("Bearer ", "")).collect()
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

/// The id of a file's content.
pub fn blob_id(content: &str) -> String {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut hasher = DefaultHasher::new();
    content.hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

/// Characters as single bytes, so that a test can write what is not UTF-8.
fn latin1(content: &str) -> Vec<u8> {
    content.chars().map(|c| u8::try_from(u32::from(c)).unwrap()).collect()
}

/// An agent calls `merge_base_branch` on pull request 7; `fallback_app` is what
/// the workflow's author wrote.
pub async fn resolve_as(
    hub: &Hub,
    fallback_app: Option<&str>,
    permissions: Value,
    more: Value,
) -> carrier_core::Result<Value> {
    resolve_in(hub, None, fallback_app, permissions, more).await
}

/// The same from an agent of `workflow`.
pub async fn resolve_in(
    hub: &Hub,
    workflow: Option<&WorkflowRef>,
    fallback_app: Option<&str>,
    permissions: Value,
    more: Value,
) -> carrier_core::Result<Value> {
    let repositories = ["acme/api".to_owned()];
    let permissions = serde_json::from_value(permissions).unwrap();
    let access = AgentAccess {
        github: &hub.github,
        repositories: &repositories,
        permissions: &permissions,
        fallback_app,
        workflow,
    };
    let arguments = with(json!({"owner": "acme", "repo": "api", "pullNumber": 7}), more);
    ResolveTool(access).call(object(arguments)).await.map(answered)
}

pub fn answered(called: Called) -> Value {
    match called {
        Called::Answer(answer) => answer,
        Called::Waits(plan) => panic!("waits for files: {plan:?}"),
    }
}

pub fn installation() -> Value {
    json!({
        "id": 42, "account": {"login": "acme", "type": "Organization"}, "repository_selection": "selected",
        "html_url": "https://github.com/organizations/acme/settings/installations/42",
    })
}
