//! The workflows that come with carrier or stand in its documentation compile
//! with the step types of this crate.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use carrier_core::model::WorkflowDefinition;
use carrier_core::step::{BuildContext, Step, StepType, StepTypeInfo, Traits};
use carrier_core::{json, Result, Value};
use carrier_graph::{Node, NodeContext, NodeError, NodeOutcome};
use carrier_net::EgressPolicy;
use carrier_steps::triggers::CRON;
use carrier_store::memory::MemoryLeaseStore;
use carrier_workflow::{Compiler, Definitions, StepRegistry};

use crate::gbrain::{
    BrainCallStep, BrainDeps, BrainMaintenanceStep, BrainNextItemStep, Brains, BrainsConfig, ServerJobs,
    ServerJobsDeps, GBRAIN_TRIGGER,
};
use crate::git::GitStep;
use crate::github::fixture::Hub;
use crate::github::{GitHubStep, GitHubTrigger};
use crate::sentry::{Sentry, SentryDeployment, SentryDeps, SentryStep, SENTRY_TRIGGER};
use crate::testing::{clients, vault, MemoryKv, MemoryRepo, Runs};

/// Step types of other crates in those workflows, and whether they may have
/// several routes.
const ELSEWHERE: [(&str, bool); 6] = [
    ("claude-agent", true),
    ("langgraph-agent", true),
    ("dynamic", true),
    ("human_approval", true),
    ("llm", true),
    ("python", false),
];
const OURS: [&str; 9] = [
    "gbrain_call",
    "gbrain_events",
    "gbrain_maintenance",
    "gbrain_next_item",
    "git",
    "github",
    "github_trigger",
    "sentry",
    "sentry_trigger",
];

/// Accepts any configuration.
struct Elsewhere(&'static str, bool);

impl StepType for Elsewhere {
    fn info(&self) -> StepTypeInfo {
        StepTypeInfo { name: self.0, label: self.0, integration: None, trigger: false }
    }

    fn traits(&self) -> Traits {
        Traits { multi_route: self.1, ..Traits::default() }
    }

    fn build(&self, _: &Step, _: &BuildContext<'_>) -> Result<Arc<dyn Node>> {
        Ok(Arc::new(Self(self.0, self.1)))
    }
}

#[async_trait]
impl Node for Elsewhere {
    async fn run(&self, _: NodeContext) -> Result<NodeOutcome, NodeError> {
        Ok(NodeOutcome::done())
    }
}

fn definitions(hub: &Hub) -> Definitions {
    let deps = BrainDeps {
        settings: None,
        teams: Arc::new(MemoryRepo::default()),
        vault: vault(&[]),
        clients: clients(),
        egress: EgressPolicy::default(),
    };
    let brains = Arc::new(Brains::new(BrainsConfig::default(), deps).unwrap());
    let jobs = Arc::new(ServerJobs::new(ServerJobsDeps {
        brains,
        values: Arc::new(MemoryKv::default()),
        leases: Arc::new(MemoryLeaseStore::default()),
        runs: Arc::new(Runs::default()),
        workflows: Arc::new(MemoryRepo::default()),
    }));
    let deps = SentryDeps { settings: None, vault: vault(&[]), clients: clients() };
    let sentry = Arc::new(Sentry::new(SentryDeployment::default(), deps));
    let mut types: Vec<Arc<dyn StepType>> = vec![
        Arc::new(CRON),
        Arc::new(GBRAIN_TRIGGER),
        Arc::new(BrainMaintenanceStep::new(jobs.clone())),
        Arc::new(BrainCallStep::new(jobs)),
        Arc::new(BrainNextItemStep),
        Arc::new(SENTRY_TRIGGER),
        Arc::new(SentryStep::new(sentry, hub.effects.clone())),
        Arc::new(GitStep::new(vec![hub.github.clone()])),
        Arc::new(GitHubTrigger::new(hub.github.clone())),
        Arc::new(GitHubStep::new(hub.github.clone(), hub.effects.clone())),
    ];
    types.extend(ELSEWHERE.map(|(name, routes)| Arc::new(Elsewhere(name, routes)) as Arc<dyn StepType>));
    let mut registry = StepRegistry::new();
    types.into_iter().for_each(|step_type| registry.register(step_type).unwrap());
    Definitions::new(Compiler::new(Arc::new(registry), None), None)
}

/// Every file below `path` with this extension.
fn files(path: &Path, extension: &str, found: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(path).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            files(&path, extension, found);
        } else if path.extension().is_some_and(|e| e == extension) {
            found.push(path);
        }
    }
}

/// The YAML blocks of a Markdown file, without their indentation.
fn yaml_blocks(text: &str) -> Vec<String> {
    let mut blocks = Vec::new();
    let mut lines = text.lines();
    while let Some(fence) = lines.next() {
        if fence.trim() == "```yaml" {
            let indent = fence.len() - fence.trim_start().len();
            let block = lines.by_ref().take_while(|line| line.trim() != "```");
            blocks.push(block.map(|line| line.get(indent..).unwrap_or_default().to_owned() + "\n").collect());
        }
    }
    blocks
}

/// `text` as a workflow, if it is one with a step of this crate.
fn workflow(source: &str, text: &str) -> Option<WorkflowDefinition> {
    let mut definition: Value = serde_norway::from_str(text).ok()?;
    let steps = definition.get("steps")?.as_array()?;
    if !steps.iter().any(|step| step["type"].as_str().is_some_and(|kind| OURS.contains(&kind))) {
        return None;
    }
    // Defaults of an integration get their id when they are installed, and
    // documentation leaves out what does not matter to it.
    let id = definition.get("default_key").or(definition.get("id")).cloned().unwrap_or(json!("wf"));
    definition["name"] = definition.get("name").cloned().unwrap_or(id.clone());
    definition["id"] = id;
    Some(serde_json::from_value(definition).unwrap_or_else(|e| panic!("{source}: {e}")))
}

#[tokio::test]
async fn shipped_and_documented_workflows_compile() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let (mut yaml, mut markdown) = (Vec::new(), Vec::new());
    ["graphs", "examples", "crates/integrations/packs"]
        .iter()
        .for_each(|directory| files(&root.join(directory), "yaml", &mut yaml));
    files(&root.join("docs"), "md", &mut markdown);
    let read = |path: &PathBuf| (path.display().to_string(), std::fs::read_to_string(path).unwrap());
    let mut sources: Vec<(String, String)> = yaml.iter().map(read).collect();
    for (path, text) in markdown.iter().map(read) {
        sources.extend(yaml_blocks(&text).into_iter().map(|block| (path.clone(), block)));
    }

    let hub = Hub::start().await;
    let definitions = definitions(&hub);
    let mut seen = Vec::new();
    for (source, text) in &sources {
        let Some(workflow) = workflow(source, text) else { continue };
        let problems = definitions.problems(&workflow).await;
        assert!(problems.is_empty(), "{source}: {problems:?}");
        seen.extend(workflow.steps.into_iter().chain(workflow.on_finish).map(|step| step.kind));
    }
    for kind in OURS {
        assert!(seen.iter().any(|s| s == kind), "no workflow with {kind} was found");
    }
    assert!(seen.len() > 100, "only {} steps", seen.len());
}
