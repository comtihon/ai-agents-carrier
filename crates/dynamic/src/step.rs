//! The step type `dynamic` and what it needs.

use std::sync::Arc;

use async_trait::async_trait;
use carrier_agents::default_agent::OwnerRuntimes;
use carrier_agents::limits::LimitPolicy;
use carrier_agents::model::Runner;
use carrier_agents::quota::QuotaQueue;
use carrier_agents::step::WorkflowScope;
use carrier_core::model::{AgentDefinition, Run, RunStatus, WorkflowDefinition};
use carrier_core::ports::{ChatAddon, LlmProvider, Notifier, Repository, RunFilter, RunListener, RunStore};
use carrier_core::step::{BuildContext, Step, StepType, StepTypeInfo, Traits};
use carrier_core::{json, Object, Result, Value};
use carrier_expr::python_str;
use carrier_graph::Node;

use crate::config::{read, DynamicConfig};
use crate::crew::{Crew, Pace};
use crate::job::JobAgent;
use crate::ledger::{Ledger, TokenEntry};
use crate::node::DynamicNode;

/// The output with what an agent proposed when the step ended without a person.
const SOLUTION: &str = "needs_human_solution";

/// The LLM that plans, where a step does not name its own.
#[derive(Clone)]
pub struct Planner {
    pub llms: Arc<dyn LlmProvider>,
    /// `None` = the default provider / its default model.
    pub provider: Option<String>,
    pub model: Option<String>,
}

/// What dynamic steps work with.
#[derive(Clone)]
pub struct DynamicDeps {
    pub runs: Arc<dyn RunStore>,
    /// The tokens used, by pull request or run.
    pub tokens: Arc<dyn Repository<TokenEntry>>,
    /// Unfiltered: who may use an agent is decided when a workflow is saved.
    pub agents: Arc<dyn Repository<AgentDefinition>>,
    pub runners: Arc<dyn Repository<Runner>>,
    /// Lets agents work; [`crate::DeployedAgents`] outside tests.
    pub workers: Arc<dyn JobAgent>,
    pub planner: Planner,
    pub queue: QuotaQueue,
    pub limits: LimitPolicy,
    pub notifier: Arc<dyn Notifier>,
    /// Finds the runtime of the built-in agent; `None` = carrier itself.
    pub owners: Option<OwnerRuntimes>,
    /// Names this process as the holder of leases; unique among replicas.
    pub instance: String,
    pub pace: Pace,
}

/// Step type `dynamic`. Register it, and [`Self::listener`] with the run
/// listeners.
#[derive(Clone)]
pub struct Dynamic {
    deps: DynamicDeps,
    crew: Arc<Crew>,
}

/// Fields outside [`DynamicConfig`].
#[derive(Default, serde::Deserialize)]
#[serde(default)]
struct Surroundings {
    output_mapping: Value,
    request_template: Option<String>,
    #[serde(flatten)]
    chat: ChatAddon,
}

impl Dynamic {
    pub fn new(deps: DynamicDeps) -> Self {
        let (runs, workers) = (Arc::clone(&deps.runs), Arc::clone(&deps.workers));
        let crew =
            Arc::new(Crew::new(runs, Ledger::new(Arc::clone(&deps.tokens)), workers, deps.instance.clone(), deps.pace));
        Self { deps, crew }
    }

    /// The process stops: leave the working agents to whoever continues their
    /// runs. Call it after the run service has shut down.
    pub async fn shut_down(&self) {
        self.crew.shut_down().await;
    }

    /// Ends what is left of a run's jobs when the run ends.
    pub fn listener(&self) -> Arc<dyn RunListener> {
        Arc::new(JobsEnd { crew: Arc::clone(&self.crew) })
    }

    /// The node of `step`, or everything that is wrong with it.
    fn node(&self, step: &Step, workflow: &WorkflowDefinition) -> Result<DynamicNode> {
        let config = DynamicConfig::of(step)?;
        let is_other = |id: &&String| {
            let other = workflow.steps.iter().find(|other| other.id == **id);
            **id != step.id && other.is_some_and(|other| other.kind == "dynamic")
        };
        if let Some(id) = config.independent_of.iter().find(|id| !is_other(id)) {
            let problem = format!("step '{}': independent_of: '{id}' is no other dynamic step", step.id);
            return Err(carrier_core::Error::Invalid(problem));
        }
        let around: Surroundings = read(step.config.clone())
            .map_err(|problem| carrier_core::Error::Invalid(format!("step '{}': {problem}", step.id)))?;
        let mapping = around.output_mapping.as_object().cloned().unwrap_or_default();
        Ok(DynamicNode {
            deps: self.deps.clone(),
            crew: Arc::clone(&self.crew),
            step_id: step.id.clone(),
            output_key: step.output_key_or_id().to_owned(),
            output_mapping: mapping.into_iter().map(|(from, to)| (from, python_str(&to))).collect(),
            request_template: around.request_template.filter(|t| !t.is_empty()),
            chat: around.chat,
            // Without the option the solution is only an output, for a workflow that asks itself.
            wants_solution: config.ask_when_stuck || json!(workflow).to_string().contains(SOLUTION),
            config,
            workflow: WorkflowScope::of(workflow),
            owner_id: workflow.ownership.owner_id.clone(),
        })
    }
}

#[async_trait]
impl StepType for Dynamic {
    fn info(&self) -> StepTypeInfo {
        StepTypeInfo { name: "dynamic", label: "Dynamic", integration: None, trigger: false }
    }

    fn traits(&self) -> Traits {
        Traits { multi_route: true, uncounted: true, ..Traits::default() }
    }

    fn implicit_reads(&self, _step: &Step, _workflow: &WorkflowDefinition) -> Option<Vec<String>> {
        // The keys of a template are found where it is written.
        Some(vec!["request".into(), "approval_history".into()])
    }

    fn build(&self, step: &Step, ctx: &BuildContext<'_>) -> Result<Arc<dyn Node>> {
        Ok(Arc::new(self.node(step, ctx.workflow)?))
    }
}

struct JobsEnd {
    crew: Arc<Crew>,
}

#[async_trait]
impl RunListener for JobsEnd {
    async fn ended(&self, run: &Run) -> Result<()> {
        if run.dynamic.is_empty() {
            return Ok(());
        }
        self.crew.leave_run(&run.id);
        let filter = RunFilter {
            parent_run_id: Some(run.id.clone()),
            include_jobs: true,
            statuses: RunStatus::INCOMPLETE.to_vec(),
            limit: 500,
            ..RunFilter::default()
        };
        // Also those that stopped to ask: nobody will answer them now.
        for job in self.crew.runs.list(&filter).await?.0 {
            self.crew.end(&job.id, "Parent run is no longer active").await?;
        }
        Ok(())
    }

    async fn deleted(&self, run: &Run) -> Result<()> {
        self.ended(run).await
    }
}

/// One entry of `approval_history`, as every approval step records it.
pub(crate) fn approval_entry(step_id: &str, verdict: &carrier_core::interrupt::Decision) -> Value {
    let corrections: Option<&Object> = Some(&verdict.corrections).filter(|c| !c.is_empty());
    json!({
        "step_id": step_id,
        "approved": verdict.approved,
        "reason": verdict.reason,
        "corrections": corrections,
        "approver_name": verdict.approver_name,
        "approver_id": verdict.approver_id,
        "approver_source": verdict.approver_source,
        "decided_at": verdict.decided_at,
    })
}
