//! The step types of gbrain. They use carrier's own credential, which agents
//! never see.

use std::sync::Arc;

use async_trait::async_trait;
use carrier_core::step::{BuildContext, Step, StepType, StepTypeInfo};
use carrier_core::{json, Error, Object, Result, Value};
use carrier_expr::render_value;
use carrier_graph::{Node, NodeContext, NodeError, NodeOutcome};
use carrier_steps::triggers::EventTrigger;
use serde::Deserialize;

use super::brain::Brain;
use super::brains::{BrainRef, Brains};
use super::client::BrainCall;
use super::events::Trigger;
use super::maintenance::{Pass, Phase, Progress as PhaseProgress, DEFAULT_MAX_BATCHES};
use crate::shared::json::text;
use crate::shared::signature::idempotency_key;
use crate::shared::steps::{flag, render, text_field, Recorder};

pub(super) const TRIGGER_TYPE: &str = "gbrain_events";
/// Every step type of this integration. Workflows with them are managed by its
/// administrators.
pub const STEP_TYPES: [&str; 4] = [TRIGGER_TYPE, "gbrain_maintenance", "gbrain_call", "gbrain_next_item"];

/// `gbrain_events`: starts a run for each event of gbrain's outbox.
pub const GBRAIN_TRIGGER: EventTrigger =
    EventTrigger::payload(TRIGGER_TYPE, "gbrain event", Some("gbrain"), "gbrain_event", |step| {
        Trigger::of(step).map(drop)
    });

const fn info(name: &'static str, label: &'static str) -> StepTypeInfo {
    StepTypeInfo { name, label, integration: Some("gbrain"), trigger: false }
}

fn missing(step: &Step, what: &str) -> Error {
    Error::Invalid(format!("step '{}': {} needs {what}", step.id, step.kind))
}

/// A number, or a template of one. Empty is none.
fn number(name: &str, value: &Value, state: &Object) -> Result<Option<f64>> {
    let value = match value {
        Value::String(template) => carrier_expr::render(template, state).trim().to_owned(),
        value => text(value),
    };
    if value.is_empty() {
        return Ok(None);
    }
    let number = value.parse::<f64>().ok().filter(|n| n.is_finite() && *n >= 0.0);
    number.map(Some).ok_or_else(|| Error::Invalid(format!("{name} must be a number, got '{value}'")))
}

/// What the steps that call gbrain share.
struct Caller {
    brains: Arc<Brains>,
    team: Option<String>,
    brain: Option<String>,
    recorder: Recorder,
}

impl Caller {
    fn new(brains: &Arc<Brains>, step: &Step, ctx: &BuildContext<'_>, brain: Option<String>, ignore: bool) -> Self {
        let team = ctx.workflow.ownership.team_id.clone();
        Self { brains: Arc::clone(brains), team, brain, recorder: Recorder::new(step, step.kind.clone(), ignore) }
    }

    async fn brain(&self, state: &Object) -> Result<Arc<Brain>> {
        let named = BrainRef::from(render(self.brain.as_ref(), state).as_str());
        self.brains.for_step(self.team.as_deref(), &named).await
    }

    fn options<'a>(&self, ctx: &'a NodeContext) -> BrainCall<'a> {
        BrainCall { run_id: Some(&ctx.run_id), timeout: Some(self.brains.step_timeout()) }
    }

    fn finish(
        &self,
        ctx: &NodeContext,
        fact: (&str, &str),
        brain: Option<&str>,
        result: Result<Object>,
    ) -> Result<NodeOutcome, NodeError> {
        let mut record = Object::from_iter([
            ("ok".to_owned(), json!(result.is_ok())),
            (fact.0.to_owned(), json!(fact.1)),
            ("brain".to_owned(), json!(brain)),
        ]);
        match result {
            Ok(fields) => {
                record.extend(fields);
                Ok(NodeOutcome::set(self.recorder.key.as_str(), record))
            }
            Err(error) => {
                record.insert("error".into(), json!(error.to_string()));
                self.recorder.fail(ctx, error, record)
            }
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
struct MaintenanceConfig {
    #[serde(default, deserialize_with = "text_field")]
    brain: Option<String>,
    #[serde(default, deserialize_with = "text_field")]
    phase: Option<String>,
    #[serde(default, deserialize_with = "text_field")]
    source_id: Option<String>,
    #[serde(default)]
    max_items: Value,
    #[serde(default)]
    max_usd_per_batch: Value,
    #[serde(default)]
    max_usd: Value,
    #[serde(default)]
    max_batches: Value,
    #[serde(default = "yes", deserialize_with = "flag")]
    until_done: bool,
    #[serde(default, deserialize_with = "flag")]
    dry_run: bool,
    #[serde(default, deserialize_with = "flag")]
    ignore_errors: bool,
}

fn yes() -> bool {
    true
}

/// `gbrain_maintenance`: one phase of gbrain's maintenance, batch by batch.
pub struct BrainMaintenanceStep {
    brains: Arc<Brains>,
}

impl BrainMaintenanceStep {
    /// The step type.
    pub fn new(brains: Arc<Brains>) -> Self {
        Self { brains }
    }
}

struct MaintenanceNode {
    caller: Caller,
    config: MaintenanceConfig,
}

impl StepType for BrainMaintenanceStep {
    fn info(&self) -> StepTypeInfo {
        info("gbrain_maintenance", "gbrain maintenance")
    }

    fn build(&self, step: &Step, ctx: &BuildContext<'_>) -> Result<Arc<dyn Node>> {
        let config: MaintenanceConfig = step.parse()?;
        if config.phase.is_none() {
            return Err(missing(step, "a phase"));
        }
        let caller = Caller::new(&self.brains, step, ctx, config.brain.clone(), config.ignore_errors);
        Ok(Arc::new(MaintenanceNode { caller, config }))
    }
}

impl MaintenanceNode {
    fn phase(&self, ctx: &NodeContext) -> Result<Phase> {
        let (config, state) = (&self.config, &*ctx.state);
        let count = |name, value| Ok::<_, Error>(number(name, value, state)?.map(|n| n as u64));
        Ok(Phase {
            phase: render(config.phase.as_ref(), state),
            key_prefix: format!("{}:{}", ctx.run_id, ctx.node),
            source_id: Some(render(config.source_id.as_ref(), state)).filter(|s| !s.is_empty()),
            max_items: count("max_items", &config.max_items)?,
            max_usd_per_batch: number("max_usd_per_batch", &config.max_usd_per_batch, state)?,
            max_usd: number("max_usd", &config.max_usd, state)?,
            max_batches: count("max_batches", &config.max_batches)?.filter(|n| *n > 0).unwrap_or(DEFAULT_MAX_BATCHES),
            until_done: config.until_done,
            dry_run: config.dry_run,
        })
    }
}

#[async_trait]
impl Node for MaintenanceNode {
    async fn run(&self, ctx: NodeContext) -> Result<NodeOutcome, NodeError> {
        let phase = render(self.config.phase.as_ref(), &ctx.state);
        let brain = self.caller.brain(&ctx.state).await;
        let id = brain.as_ref().ok().map(|b| b.id().to_owned());
        let progress = ctx.scratch.as_ref().and_then(|s| PhaseProgress::deserialize(s).ok());
        let work = async { self.phase(&ctx)?.run(&brain?.client().await?, self.caller.options(&ctx), progress).await };
        let result = match work.await {
            Ok(Pass::Busy(after, progress)) => return Ok(NodeOutcome::again(after, json!(progress))),
            Ok(Pass::Ended(outcome)) => match json!(outcome) {
                Value::Object(fields) => Ok(fields),
                _ => Err(Error::internal("an outcome is an object")),
            },
            Err(error) => Err(error),
        };
        self.caller.finish(&ctx, ("phase", &phase), id.as_deref(), result)
    }
}

#[derive(Debug, Clone, Deserialize)]
struct CallConfig {
    #[serde(default, deserialize_with = "text_field")]
    brain: Option<String>,
    #[serde(default, deserialize_with = "text_field")]
    operation: Option<String>,
    #[serde(default)]
    arguments: Option<Object>,
    #[serde(default, deserialize_with = "flag")]
    ignore_errors: bool,
}

/// `gbrain_call`: one allowed operation.
pub struct BrainCallStep {
    brains: Arc<Brains>,
}

impl BrainCallStep {
    /// The step type.
    pub fn new(brains: Arc<Brains>) -> Self {
        Self { brains }
    }
}

struct CallNode {
    caller: Caller,
    operation: String,
    arguments: Value,
}

impl StepType for BrainCallStep {
    fn info(&self) -> StepTypeInfo {
        info("gbrain_call", "gbrain call")
    }

    fn build(&self, step: &Step, ctx: &BuildContext<'_>) -> Result<Arc<dyn Node>> {
        let config: CallConfig = step.parse()?;
        let operation = config.operation.map(|o| o.trim().to_owned()).filter(|o| !o.is_empty());
        let operation = operation.ok_or_else(|| missing(step, "an operation"))?;
        let named = |error| Error::Invalid(format!("step '{}': {error}", step.id));
        self.brains.check_operation(&operation).map_err(named)?;
        let caller = Caller::new(&self.brains, step, ctx, config.brain, config.ignore_errors);
        Ok(Arc::new(CallNode { caller, operation, arguments: Value::Object(config.arguments.unwrap_or_default()) }))
    }
}

impl CallNode {
    fn arguments(&self, ctx: &NodeContext) -> Object {
        let mut arguments = match render_value(&self.arguments, &ctx.state) {
            Value::Object(arguments) => arguments,
            _ => Object::new(),
        };
        let repeatable = matches!(self.operation.as_str(), "run_maintenance" | "submit_maintenance_result");
        if repeatable && !arguments.get("idempotency_key").is_some_and(carrier_expr::truthy) {
            let of = |name: &str| arguments.get(name).map(text).unwrap_or_default();
            let (phase, item, cursor) = (of("phase"), of("item_id"), of("cursor"));
            let key = idempotency_key(&[&ctx.run_id, &ctx.node, &self.operation, &phase, &item, &cursor]);
            arguments.insert("idempotency_key".into(), json!(key));
        }
        arguments
    }
}

#[async_trait]
impl Node for CallNode {
    async fn run(&self, ctx: NodeContext) -> Result<NodeOutcome, NodeError> {
        let brain = self.caller.brain(&ctx.state).await;
        let id = brain.as_ref().ok().map(|b| b.id().to_owned());
        let work = async {
            let client = brain?.client().await?;
            let answer = client.call(&self.operation, &self.arguments(&ctx), self.caller.options(&ctx)).await?;
            Ok(Object::from_iter([("result".to_owned(), answer)]))
        };
        let result = work.await;
        self.caller.finish(&ctx, ("operation", &self.operation), id.as_deref(), result)
    }
}

/// `gbrain_next_item`: the next planned item at each visit, null at the end or
/// when the item does not fit into the budget.
pub struct BrainNextItemStep;

#[derive(Debug, Clone, Deserialize)]
struct NextItemConfig {
    #[serde(default, deserialize_with = "text_field")]
    items: Option<String>,
    #[serde(default)]
    max_usd: Value,
}

struct NextItemNode {
    items: Value,
    max_usd: Value,
    output_key: String,
    progress_key: String,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Progress {
    index: usize,
    budget_used_usd: f64,
}

impl StepType for BrainNextItemStep {
    fn info(&self) -> StepTypeInfo {
        info("gbrain_next_item", "gbrain next item")
    }

    fn implicit_reads(&self, step: &Step, _: &carrier_core::model::WorkflowDefinition) -> Option<Vec<String>> {
        Some(vec![progress_key(step)])
    }

    fn build(&self, step: &Step, _: &BuildContext<'_>) -> Result<Arc<dyn Node>> {
        let config: NextItemConfig = step.parse()?;
        let items = config.items.map(|i| i.trim().to_owned()).filter(|i| !i.is_empty());
        let items = items.ok_or_else(|| missing(step, "items (e.g. \"{plan.result.items}\")"))?;
        Ok(Arc::new(NextItemNode {
            items: Value::String(items),
            max_usd: config.max_usd,
            output_key: step.output_key_or_id().to_owned(),
            progress_key: progress_key(step),
        }))
    }
}

fn progress_key(step: &Step) -> String {
    format!("_gbrain_items_{}", step.id)
}

#[async_trait]
impl Node for NextItemNode {
    async fn run(&self, ctx: NodeContext) -> Result<NodeOutcome, NodeError> {
        let state = &*ctx.state;
        let items = render_value(&self.items, state);
        let items = crate::shared::json::items(&items);
        let progress = state.get(&self.progress_key).and_then(|p| Progress::deserialize(p).ok());
        let Progress { mut index, budget_used_usd: mut spent } = progress.unwrap_or_default();
        let budget = number("max_usd", &self.max_usd, state).map_err(NodeError::fatal)?;
        let mut item = Value::Null;
        let mut stopped = None;
        if let Some(next) = items.get(index) {
            let cost = text(&next["max_usd"]).parse::<f64>().unwrap_or_default();
            if budget.is_some_and(|budget| spent + cost > budget) {
                stopped = Some("max_usd");
            } else {
                item = next.clone();
                index += 1;
                spent = ((spent + cost) * 1e6).round() / 1e6;
            }
        }
        let progress = json!({"index": index, "total": items.len(), "budget_used_usd": spent, "stopped": stopped});
        Ok(NodeOutcome::Done(Object::from_iter([
            (self.output_key.clone(), item),
            (self.progress_key.clone(), progress),
        ])))
    }
}
