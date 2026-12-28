//! The step types of gbrain. They use carrier's own credential, which agents
//! never see.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use carrier_core::step::{BuildContext, Step, StepType, StepTypeInfo};
use carrier_core::{json, Error, Object, Result, Value};
use carrier_expr::render_value;
use carrier_graph::{Node, NodeContext, NodeError, NodeOutcome};
use carrier_steps::triggers::{CronConfig, EventTrigger, CRON};
use serde::Deserialize;

use super::brains::BrainRef;
use super::client::BrainCall;
use super::events::Trigger;
use super::jobs::ServerJobs;
use super::maintenance::{Pass, Phase, Progress as PhaseProgress, DEFAULT_MAX_BATCHES};
use super::turns::{from_event, occasion, skipped, Admission, Turn, Work};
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

/// A run an event started waits this long, this often, for another run that is
/// at the same phase: that one may have passed what the event is about.
const TURN_WAIT: Duration = Duration::from_secs(15);
const MAX_TURN_WAITS: u64 = 120;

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
    jobs: Arc<ServerJobs>,
    team: Option<String>,
    /// Of the `cron` steps of the workflow, by step.
    schedules: HashMap<String, String>,
    brain: Option<String>,
    recorder: Recorder,
}

impl Caller {
    fn new(jobs: &Arc<ServerJobs>, step: &Step, ctx: &BuildContext<'_>, brain: Option<String>, ignore: bool) -> Self {
        let schedule = |step: &Step| Some((step.id.clone(), CronConfig::of(step).ok()?.timing?.to_string()));
        Self {
            jobs: Arc::clone(jobs),
            team: ctx.workflow.ownership.team_id.clone(),
            schedules: ctx.workflow.steps.iter().filter(|s| s.kind == CRON.info.name).filter_map(schedule).collect(),
            brain,
            recorder: Recorder::new(step, step.kind.clone(), ignore),
        }
    }

    fn named(&self, state: &Object) -> BrainRef {
        BrainRef::from(render(self.brain.as_ref(), state).as_str())
    }

    /// May this step run `phase` now, and by which brain? A run that only
    /// looks (`counts` false) leaves its time to others.
    async fn admit(&self, ctx: &NodeContext, phase: &str, inline: bool, counts: bool) -> Result<Admission> {
        let work = Work {
            team: self.team.as_deref(),
            brain: self.named(&ctx.state),
            phase,
            run: &ctx.run_id,
            node: inline.then_some(ctx.node.as_str()),
            occasion: occasion(&ctx.state, |step| self.schedules.get(step).cloned()).filter(|_| counts),
        };
        self.jobs.admit(&work).await
    }

    fn options<'a>(&self, ctx: &'a NodeContext) -> BrainCall<'a> {
        BrainCall { run_id: Some(&ctx.run_id), timeout: Some(self.jobs.brains().step_timeout()) }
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
    jobs: Arc<ServerJobs>,
}

impl BrainMaintenanceStep {
    /// The step type.
    pub fn new(jobs: Arc<ServerJobs>) -> Self {
        Self { jobs }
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
        let caller = Caller::new(&self.jobs, step, ctx, config.brain.clone(), config.ignore_errors);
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
        let fact = ("phase", phase.as_str());
        let jobs = &self.caller.jobs;
        let progress = ctx.scratch.as_ref().and_then(|s| PhaseProgress::deserialize(s).ok()).unwrap_or_default();
        let mut held = ctx.scratch.as_ref().and_then(|s| Turn::deserialize(&s["turn"]).ok());
        if let Some(held) = &mut held {
            // A pass that was cut off or failed since may have done a batch.
            held.is_first &= progress.is_idle() && !ctx.recovered && ctx.attempt == 1;
        }
        let mut admitted = self.caller.admit(&ctx, &phase, true, !self.config.dry_run).await;
        match (held, &mut admitted) {
            (Some(held), Ok(Admission::Go(_, Some(turn)))) if held.is_same(turn) => turn.is_first |= held.is_first,
            // Disabled meanwhile, or on another server.
            (Some(held), _) => {
                if held.is_first {
                    jobs.unserve(&held).await;
                }
                jobs.give_back(held).await;
            }
            (None, _) => {}
        }
        let (brain, turn) = match admitted {
            Ok(Admission::Go(brain, turn)) => (brain, turn),
            Ok(Admission::Busy(why)) => {
                let waits = ctx.scratch.as_ref().and_then(|s| s["turn_waits"].as_u64()).unwrap_or_default();
                if from_event(&ctx.state) && waits < MAX_TURN_WAITS {
                    return Ok(NodeOutcome::again(TURN_WAIT, json!({ "turn_waits": waits + 1 })));
                }
                return self.caller.finish(&ctx, fact, None, Ok(skipped(&why)));
            }
            Ok(Admission::Skip(why)) => return self.caller.finish(&ctx, fact, None, Ok(skipped(&why))),
            Err(error) => return self.caller.finish(&ctx, fact, None, Err(error)),
        };
        let work = async {
            Ok::<_, Error>(self.phase(&ctx)?.run(&brain.client().await?, self.caller.options(&ctx), progress).await)
        };
        let (result, idle) = match work.await {
            // Keeps its turn meanwhile.
            Ok(Pass::Busy(after, progress)) => {
                let mut scratch = json!(progress);
                scratch["turn"] = json!(turn);
                return Ok(NodeOutcome::again(after, scratch));
            }
            Ok(Pass::Ended(outcome)) => match json!(outcome) {
                Value::Object(fields) => (Ok(fields), false),
                _ => (Err(Error::internal("an outcome is an object")), false),
            },
            Ok(Pass::Failed { error, idle }) => (Err(error), idle),
            // gbrain was not asked.
            Err(error) => (Err(error), true),
        };
        if let Some(turn) = turn {
            if idle && turn.is_first {
                jobs.unserve(&turn).await;
            }
            jobs.give_back(turn).await;
        }
        self.caller.finish(&ctx, fact, Some(brain.id()), result)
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
    jobs: Arc<ServerJobs>,
}

impl BrainCallStep {
    /// The step type.
    pub fn new(jobs: Arc<ServerJobs>) -> Self {
        Self { jobs }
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
        self.jobs.brains().check_operation(&operation).map_err(named)?;
        let caller = Caller::new(&self.jobs, step, ctx, config.brain, config.ignore_errors);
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
        let fact = ("operation", self.operation.as_str());
        let arguments = self.arguments(&ctx);
        let inline = self.operation == "run_maintenance";
        let admitted = if inline || matches!(fact.1, "plan_maintenance" | "submit_maintenance_result") {
            let phase = arguments.get("phase").map(text).unwrap_or_default();
            let counts = !arguments.get("dry_run").is_some_and(carrier_expr::truthy);
            self.caller.admit(&ctx, &phase, inline, counts).await
        } else {
            let (team, named) = (self.caller.team.as_deref(), self.caller.named(&ctx.state));
            self.caller.jobs.brains().for_step(team, &named).await.map(|brain| Admission::Go(brain, None))
        };
        let (brain, turn) = match admitted {
            Ok(Admission::Go(brain, turn)) => (brain, turn),
            Ok(Admission::Skip(why) | Admission::Busy(why)) => {
                return self.caller.finish(&ctx, fact, None, Ok(skipped(&why)));
            }
            Err(error) => return self.caller.finish(&ctx, fact, None, Err(error)),
        };
        let (result, idle) = match brain.client().await {
            Ok(client) => {
                let answer = client.call(&self.operation, &arguments, self.caller.options(&ctx)).await;
                let idle = answer.as_ref().is_err_and(|refused| !refused.error.is_transient());
                (answer.map_err(Error::from), idle)
            }
            Err(error) => (Err(error), true),
        };
        let result = result.map(|answer| Object::from_iter([("result".to_owned(), answer)]));
        if let Some(turn) = turn {
            if idle && turn.is_first {
                self.caller.jobs.unserve(&turn).await;
            }
            // A planned phase is worked on until its run ends.
            if inline {
                self.caller.jobs.give_back(turn).await;
            }
        }
        self.caller.finish(&ctx, fact, Some(brain.id()), result)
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
