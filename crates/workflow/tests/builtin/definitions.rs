//! The workflows that come with carrier compile.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use carrier_core::model::{Caller, WorkflowDefinition};
use carrier_core::step::{BuildContext, Step, StepType, StepTypeInfo, Traits};
use carrier_core::{json, Result, Value};
use carrier_graph::{Node, NodeContext, NodeError, NodeOutcome};
use carrier_store::Store;
use carrier_workflow::packs::Pack;

use crate::database::Database;
use crate::world::{Ground, World};

/// Step types of agents and integrations, which live in crates above this one:
/// name, whether it starts runs, whether it may have several routes.
const ELSEWHERE: [(&str, bool, bool); 8] = [
    ("claude-agent", false, true),
    ("langgraph-agent", false, true),
    ("sentry", false, false),
    ("sentry_trigger", true, false),
    ("gbrain_call", false, false),
    ("gbrain_events", false, false),
    ("gbrain_maintenance", false, false),
    ("gbrain_next_item", false, false),
];

/// Accepts any configuration.
struct Elsewhere(&'static str, Traits);

impl StepType for Elsewhere {
    fn info(&self) -> StepTypeInfo {
        StepTypeInfo { name: self.0, label: self.0, integration: None, trigger: self.1.trigger }
    }

    fn traits(&self) -> Traits {
        self.1
    }

    fn build(&self, _: &Step, _: &BuildContext<'_>) -> Result<Arc<dyn Node>> {
        Ok(Arc::new(Self(self.0, self.1)))
    }
}

#[async_trait::async_trait]
impl Node for Elsewhere {
    async fn run(&self, _: NodeContext) -> Result<NodeOutcome, NodeError> {
        Ok(NodeOutcome::done())
    }
}

fn elsewhere() -> Vec<Arc<dyn StepType>> {
    let stand_in = |(name, trigger, multi_route)| {
        Arc::new(Elsewhere(name, Traits { trigger, multi_route, ..Traits::default() })) as Arc<dyn StepType>
    };
    ELSEWHERE.into_iter().map(stand_in).collect()
}

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

pub fn shipped(path: &str) -> WorkflowDefinition {
    let text = std::fs::read_to_string(root().join(path)).unwrap();
    let mut definition: Value = serde_norway::from_str(&text).unwrap_or_else(|e| panic!("{path}: {e}"));
    // Defaults of an integration get their id when they are installed.
    if let Some(key) = definition.get("default_key").cloned() {
        definition["id"] = key;
    }
    serde_json::from_value(definition).unwrap_or_else(|e| panic!("{path}: {e}"))
}

/// Every workflow file below `directory`, by path from the repository's root.
fn files(directory: &str, found: &mut Vec<String>) {
    for entry in std::fs::read_dir(root().join(directory)).unwrap() {
        let entry = entry.unwrap();
        let path = format!("{directory}/{}", entry.file_name().to_str().unwrap());
        // Agent definitions are not workflows.
        if entry.file_type().unwrap().is_dir() && !path.ends_with("/agents") {
            files(&path, found);
        } else if path.ends_with(".yaml") {
            found.push(path);
        }
    }
}

#[tokio::test]
async fn every_shipped_workflow_compiles() {
    let ground = Ground::new(Database::Memory(Store::memory()));
    let builtin = World::on(ground.clone(), "builtin").await;
    let all = World::with_types(ground, "all", elsewhere()).await;
    let mut paths = Vec::new();
    ["examples/workflows", "graphs", "graph_definitions"].into_iter().for_each(|d| files(d, &mut paths));
    assert!(paths.len() >= 20, "{paths:?}");

    for integration in ["gbrain", "sentry"] {
        let directory = format!("graphs/integrations/{integration}");
        let pack = Pack::load(&root().join(&directory), integration).unwrap();
        let shipped = paths.iter().filter(|path| path.starts_with(&directory)).count();
        assert_eq!(pack.workflows.len(), shipped, "{integration}");
    }

    let mut needs_more = BTreeMap::new();
    for path in &paths {
        let workflow = shipped(path);
        let mut missing: Vec<&str> =
            ELSEWHERE.iter().map(|t| t.0).filter(|name| workflow.steps.iter().any(|s| s.kind == *name)).collect();
        missing.sort_unstable();
        if missing.is_empty() {
            let problems = builtin.definitions.problems(&workflow).await;
            assert!(problems.is_empty(), "{path}: {problems:?}");
        } else {
            needs_more.insert(path.as_str(), missing);
        }
        let problems = all.definitions.problems(&workflow).await;
        assert!(problems.is_empty(), "{path}: {problems:?}");
    }
    let builtin_only: Vec<&str> = paths.iter().map(String::as_str).filter(|p| !needs_more.contains_key(p)).collect();
    for path in ["daily-digest", "incident-war-room", "parallel-triage"] {
        assert!(builtin_only.contains(&&*format!("examples/workflows/{path}.yaml")), "{builtin_only:?}");
    }
}

#[tokio::test]
async fn shipped_workflows_can_be_saved_and_their_moved_days_are_listed() {
    let ground = Ground::new(Database::Memory(Store::memory()));
    let world = World::with_types(ground, "a", elsewhere()).await;
    let mut digest = shipped("examples/workflows/daily-digest.yaml");
    world.definitions.prepare(&Caller::System, &mut digest).await.unwrap();
    let workflows = world.store.repository::<WorkflowDefinition>();
    workflows.put(&digest).await.unwrap();
    // The script of `window` went to the library.
    assert_eq!(digest.steps[1].config["script_id"], "daily-digest-window");
    let notices = world.definitions.check_stored(&*workflows).await.unwrap();
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert!(notices[0].message.contains("fired on Tue,Wed,Thu,Fri,Sat"), "{notices:?}");
}

#[tokio::test]
async fn readers_of_the_old_shape_of_answers_are_listed() {
    let world = World::new(Database::Memory(Store::memory())).await;
    let ask = json!({"id": "ask", "type": "ask_context", "questions": ["Where?"], "output_key": "answers"});
    let old = json!({"id": "old", "type": "python", "code": "output = state['answers']['corrections']['0']"});
    let gate = json!({"id": "gate", "type": "switch", "routes": [{"when": "answers.get('approved')", "next": "new"},
        {"next": "END"}]});
    let new = json!({"id": "new", "type": "python", "code": "output = state['answers']['0']"});
    world.save(json!({"id": "wf", "steps": [ask, old, gate, new]})).await;
    let notices = world.definitions.check_stored(&*world.store.repository()).await.unwrap();
    let steps: Vec<_> = notices.iter().map(|n| n.step_id.as_deref().unwrap()).collect();
    assert_eq!(steps, ["old", "gate"], "{notices:?}");
    assert!(notices[0].message.contains("answers.corrections") && notices[0].message.contains("answers['0']"));
}

#[tokio::test]
async fn readers_of_an_error_that_ends_the_run_are_listed() {
    let world = World::new(Database::Memory(Store::memory())).await;
    let steps = |fields: Value| {
        let mut ask = json!({"id": "ask", "type": "python", "code": "output = 1", "output_key": "answer"});
        ask.as_object_mut().unwrap().extend(fields.as_object().unwrap().clone());
        json!([ask, {"id": "tell", "type": "slack", "channel": "C", "text": "{answer.error}"}])
    };
    world.save(json!({"id": "ends", "steps": steps(json!({}))})).await;
    world.save(json!({"id": "goes-on", "steps": steps(json!({"ignore_errors": true}))})).await;
    world.save(json!({"id": "older", "steps": steps(json!({"fail_on_error": false}))})).await;
    let notices = world.definitions.check_stored(&*world.store.repository()).await.unwrap();
    let found: Vec<_> = notices.iter().map(|n| (n.workflow_id.as_str(), n.step_id.as_deref().unwrap())).collect();
    assert_eq!(found, [("ends", "tell")], "{notices:?}");
    assert!(notices[0].message.contains("answer.error") && notices[0].message.contains("when step 'ask' fails"));
}
