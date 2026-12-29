//! Against real git repositories on disk.

mod admin;
mod edits;
mod exports;
mod files;
mod leaks;
mod reviews;
mod syncing;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use carrier_agents::model::{Runner, RuntimePool};
use carrier_auth::access::Catalog;
use carrier_auth::directory::Team;
use carrier_core::model::{AgentDefinition, Caller, Permission, ResourceKind, Subject, WorkflowDefinition};
use carrier_core::ports::Repository;
use carrier_core::step::{BuildContext, Step, StepType, StepTypeInfo};
use carrier_core::{json, Object, Result, Value};
use carrier_graph::{Node, NodeContext, NodeError, NodeOutcome};
use carrier_steps::scripts::ScriptDefinition;
use carrier_store::MemoryStore;
use carrier_workflow::compile::Compiler;
use carrier_workflow::definition::Definitions as Preparation;
use carrier_workflow::StepRegistry;
use ring::rand::SystemRandom;
use ring::signature::{EcdsaKeyPair, KeyPair, ECDSA_P256_SHA256_FIXED_SIGNING};
use tempfile::TempDir;

use super::*;
use crate::github::GitHub;
use crate::shared::claims::Claims;
use crate::shared::secrets::Vault;
use crate::testing::{vault, MemoryRepo, Secrets};

/// Run git as whoever changes the repository.
fn git(directory: &Path, arguments: &[&str]) -> Result<String, String> {
    let fixed = ["-c", "user.name=t", "-c", "user.email=t@example.com", "-c", "core.autocrlf=false"];
    let output = Command::new("git")
        .args(fixed)
        .args(arguments)
        .current_dir(directory)
        .env("GIT_CONFIG_GLOBAL", if cfg!(windows) { "nul" } else { "/dev/null" })
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .unwrap();
    let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).trim().to_owned();
    if output.status.success() {
        Ok(text(&output.stdout))
    } else {
        Err(text(&output.stderr))
    }
}

/// A bare repository and a clone to change it from.
struct Origin {
    dir: TempDir,
    url: String,
}

impl Origin {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        git(dir.path(), &["init", "-q", "--bare", "-b", "main", "origin.git"]).unwrap();
        git(dir.path(), &["init", "-q", "-b", "main", "work"]).unwrap();
        let url = url::Url::from_file_path(dir.path().join("origin.git")).unwrap().to_string();
        git(&dir.path().join("work"), &["remote", "add", "origin", &url]).unwrap();
        Self { dir, url }
    }

    fn work(&self) -> PathBuf {
        self.dir.path().join("work")
    }

    fn text(&self, path: &str, text: &str) -> &Self {
        let file = self.work().join(path);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, text).unwrap();
        self
    }

    fn write(&self, path: &str, item: &Value) -> &Self {
        self.text(path, &item.to_string())
    }

    fn remove(&self, path: &str) -> &Self {
        std::fs::remove_file(self.work().join(path)).unwrap();
        self
    }

    /// Commit and push; the new commit.
    fn push(&self) -> String {
        git(&self.work(), &["add", "-A"]).unwrap();
        git(&self.work(), &["commit", "-qm", "change"]).unwrap();
        git(&self.work(), &["push", "-q", "origin", "HEAD:main"]).unwrap();
        git(&self.work(), &["rev-parse", "HEAD"]).unwrap()
    }

    fn show(&self, path: &str) -> Result<String, String> {
        git(&self.dir.path().join("origin.git"), &["show", &format!("main:{path}")])
    }

    fn log(&self) -> String {
        git(&self.dir.path().join("origin.git"), &["log", "--format=%an|%ae|%cn|%s|%b", "main"]).unwrap()
    }
}

/// A step type that does nothing; one of its steps may name a workflow, which
/// must exist.
struct Plain(&'static str, Arc<MemoryRepo<WorkflowDefinition>>);

#[async_trait]
impl StepType for Plain {
    fn info(&self) -> StepTypeInfo {
        StepTypeInfo { name: self.0, label: self.0, integration: None, trigger: false }
    }
    fn build(&self, _: &Step, _: &BuildContext<'_>) -> Result<Arc<dyn Node>> {
        Ok(Arc::new(Nothing))
    }
    async fn check_references(&self, step: &Step, _: &BuildContext<'_>) -> Result<Vec<String>> {
        let Some(id) = step.config.get("workflow_id").and_then(Value::as_str) else { return Ok(Vec::new()) };
        let missing = self.1.get(id).await?.is_none();
        Ok(missing.then(|| format!("workflow '{id}' does not exist")).into_iter().collect())
    }
}

struct Nothing;

#[async_trait]
impl Node for Nothing {
    async fn run(&self, _: NodeContext) -> Result<NodeOutcome, NodeError> {
        Ok(NodeOutcome::Done(Object::new()))
    }
}

#[derive(Default)]
struct Followed(Mutex<Vec<String>>);

#[async_trait]
impl ItemFollower for Followed {
    async fn workflow_saved(&self, workflow: &WorkflowDefinition) {
        self.0.lock().unwrap().push(format!("saved {}", workflow.id));
    }
    async fn deleted(&self, kind: ResourceKind, id: &str) {
        self.0.lock().unwrap().push(format!("deleted {} {id}", kind.label()));
    }
}

/// A carrier with nothing in it but one team, `t1`.
struct World {
    agents: Arc<MemoryRepo<AgentDefinition>>,
    scripts: Arc<MemoryRepo<ScriptDefinition>>,
    workflows: Arc<MemoryRepo<WorkflowDefinition>>,
    pools: Arc<MemoryRepo<RuntimePool>>,
    runners: Arc<MemoryRepo<Runner>>,
    repos: Arc<MemoryRepo<DefinitionRepo>>,
    records: Arc<MemoryRepo<ItemRecord>>,
    changes: Arc<MemoryRepo<ItemChange>>,
    followed: Arc<Followed>,
    service: Arc<DefinitionRepos>,
}

impl World {
    async fn new() -> Self {
        Self::with(vault(&["github.com"]), None).await
    }

    async fn with(vault: Vault, webhook_secret: Option<&str>) -> Self {
        Self::build(vault, webhook_secret, None).await
    }

    async fn build(vault: Vault, webhook_secret: Option<&str>, github: Option<Arc<GitHub>>) -> Self {
        let (agents, workflows) = (Arc::<MemoryRepo<_>>::default(), Arc::<MemoryRepo<_>>::default());
        let (pools, runners) = (Arc::<MemoryRepo<_>>::default(), Arc::<MemoryRepo<_>>::default());
        let (repos, scripts) = (Arc::<MemoryRepo<_>>::default(), Arc::<MemoryRepo<ScriptDefinition>>::default());
        let (records, changes) = (Arc::<MemoryRepo<_>>::default(), Arc::<MemoryRepo<_>>::default());
        let followed = Arc::<Followed>::default();
        let teams = MemoryRepo::<Team>::default();
        teams.put(&serde_json::from_value(json!({"id": "t1", "name": "Team"})).unwrap()).await.unwrap();
        let mut registry = StepRegistry::new();
        for kind in ["llm", "python"] {
            registry.register(Arc::new(Plain(kind, Arc::clone(&workflows)))).unwrap();
        }
        let catalog = Catalog::new(None)
            .with::<AgentDefinition>(agents.clone())
            .with::<WorkflowDefinition>(workflows.clone())
            .with::<ScriptDefinition>(scripts.clone())
            .with::<RuntimePool>(pools.clone())
            .with::<Runner>(runners.clone());
        let items = Items {
            agents: agents.clone(),
            scripts: scripts.clone(),
            workflows: workflows.clone(),
            pools: pools.clone(),
            runners: runners.clone(),
            catalog: Arc::new(catalog),
            preparation: Preparation::new(Compiler::new(Arc::new(registry), None), None),
            follower: followed.clone(),
        };
        let store = MemoryStore::new();
        let config = ReposConfig {
            api_prefix: "/api/v1".into(),
            git_timeout: Duration::from_secs(60),
            private_hosts: Vec::new(),
            commit_email: "carrier@example.invalid".into(),
            webhook_secret: webhook_secret.map(str::to_owned),
        };
        let deps = ReposDeps {
            repos: repos.clone(),
            records: records.clone(),
            changes: changes.clone(),
            items,
            teams: Arc::new(teams),
            leases: Arc::new(store.leases()),
            claims: Claims::new(Arc::new(store.key_values()), "definition_repos"),
            vault,
            config_secrets: Arc::new(Secrets([("GIT_TOKEN".to_owned(), "from-config".to_owned())].into())),
            github,
        };
        let service = Arc::new(DefinitionRepos::new(config, deps));
        Self { agents, scripts, workflows, pools, runners, repos, records, changes, followed, service }
    }

    /// Connect `origin` as `market` with these settings on top, and sync.
    async fn connect(&self, origin: &Origin, settings: Value) -> RepoStatus {
        let mut body = json!({"id": "market", "name": "Market", "url": origin.url});
        body.as_object_mut().unwrap().extend(crate::testing::object(settings));
        self.service.add(&admin(), RepoInput::parse(body).unwrap()).await.unwrap();
        self.sync().await
    }

    async fn sync(&self) -> RepoStatus {
        self.service.sync("market", true).await.unwrap()
    }

    fn agent(&self, id: &str) -> Option<AgentDefinition> {
        self.agents.0.lock().unwrap().get(id).cloned()
    }

    fn workflow(&self, id: &str) -> Option<WorkflowDefinition> {
        self.workflows.0.lock().unwrap().get(id).cloned()
    }

    fn followed(&self) -> Vec<String> {
        std::mem::take(&mut self.followed.0.lock().unwrap())
    }
}

fn user(id: &str, name: &str, is_super_admin: bool) -> Caller {
    let subject = Subject {
        id: id.into(),
        name: Some(name.into()),
        email: Some("ada@example.com".into()),
        is_super_admin,
        team: None,
        roles: Default::default(),
        approvals: Default::default(),
    };
    Caller::User { subject, permissions: [Permission::Access, Permission::Admin].into() }
}

fn admin() -> Caller {
    user("u-admin", "Ada Admin", true)
}

fn reviewer() -> Value {
    json!({"id": "reviewer", "name": "Reviewer", "description": "reviews code",
           "agent_input": {"system_prompt": "hi"}})
}

fn review() -> Value {
    json!({"id": "review", "name": "Review", "steps": [{"id": "a", "type": "llm", "prompt": "x"}]})
}

/// `item` with `field` set.
fn with(mut item: Value, field: &str, value: Value) -> Value {
    item[field] = value;
    item
}

/// The public key of a new machine, and its thumbprint.
fn device() -> (Value, String) {
    let random = SystemRandom::new();
    let key = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &random).unwrap();
    let key = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, key.as_ref(), &random).unwrap();
    let (x, y) = key.public_key().as_ref()[1..].split_at(32);
    let encode = |part: &[u8]| carrier_net::jws::encode(part);
    let jwk = json!({"kty": "EC", "crv": "P-256", "x": encode(x), "y": encode(y)});
    let thumbprint = carrier_auth::identity::jwk_thumbprint(jwk.as_object().unwrap()).unwrap();
    (jwk, thumbprint)
}
