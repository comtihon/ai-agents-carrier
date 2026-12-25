//! One execution of a dynamic step.
//!
//! The plan is a record on the run, written before anything it asks for is
//! done. So the node keeps nothing that matters: whichever process executes it
//! next goes on from the record and finds the attempts by their job runs.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use async_trait::async_trait;
use carrier_agents::concurrency::acp_agent;
use carrier_agents::default_agent::DEFAULT_AGENT_ID;
use carrier_agents::limits::{llm_quota_key, quota_key};
use carrier_agents::step::WorkflowScope;
use carrier_agents::usage::RuntimeSelection;
use carrier_core::interrupt::{Decision as Verdict, Resume, Waiting};
use carrier_core::model::{AgentDefinition, Run, RunPause, RuntimeKind};
use carrier_core::ports::{ChatAddon, Suspension};
use carrier_core::{json, Error, Object, Result, Value};
use carrier_expr::{python_str, render};
use carrier_graph::{Node, NodeContext, NodeError, NodeOutcome};
use carrier_net::mask::masker;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::casting::Cast;
use crate::config::DynamicConfig;
use crate::crew::{Crew, Kept, Room};
use crate::dag::{lifted_outputs, reset_for_retry, result_of, Dag, Launch, QuotaNews, Scope};
use crate::job::JobTask;
use crate::ledger::Account;
use crate::meta::{roster, LlmMetaAgent};
use crate::outcome::{JobEvent, News};
use crate::pass::{Next, Pass, Resolution};
use crate::quota::{Entry, StepQuota};
use crate::record::{AttemptStatus, DynamicRecord, DynamicStatus};
use crate::step::{approval_entry, DynamicDeps};

const HISTORY: &str = "approval_history";

pub(crate) struct DynamicNode {
    pub deps: DynamicDeps,
    pub crew: Arc<Crew>,
    pub step_id: String,
    pub output_key: String,
    pub output_mapping: Vec<(String, String)>,
    pub request_template: Option<String>,
    pub chat: ChatAddon,
    pub config: DynamicConfig,
    pub workflow: WorkflowScope,
    pub owner_id: Option<String>,
}

/// What the step knows of its suspension when it is continued.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct Scratch {
    /// The decisions a person was asked about. A verdict is about these, not
    /// about others that may be open by the time it is delivered again.
    decisions: Vec<String>,
    /// Jobs were running, and nothing was left to do.
    watching: bool,
}

#[async_trait]
impl Node for DynamicNode {
    async fn run(&self, ctx: NodeContext) -> Result<NodeOutcome, NodeError> {
        let resume = Resume::of(&ctx)?;
        let scratch = ctx.scratch.clone();
        let scratch: Scratch = scratch.and_then(|s| serde_json::from_value(s).ok()).unwrap_or_default();
        if scratch.watching && resume.is_none() {
            if let Some(outcome) = self.glance(&ctx).await? {
                return Ok(outcome);
            }
        }
        let run = self.deps.runs.get(&ctx.run_id).await?.ok_or_else(|| Error::not_found("run", &ctx.run_id))?;
        let (mut record, leftover) = self.record(&ctx, &run)?;
        let scope = match self.scope(&ctx, &run, &mut record.cast).await? {
            Ok(scope) => scope,
            Err(error) => return Ok(failed(Object::new(), error)),
        };
        let room = self.crew.find(&ctx.run_id, &self.step_id).filter(|_| carrier_core::step::is_replay(&ctx));
        for child in leftover {
            self.crew.end(&child, "Superseded by a retry of the run").await?;
        }
        let execution = Execution::new(self, &ctx, &scope, run, record, room);
        Ok(execution.run(resume, scratch).await?)
    }
}

fn failed(mut update: Object, error: String) -> NodeOutcome {
    update.insert("error".into(), error.clone().into());
    NodeOutcome::Failed { update, error }
}

impl DynamicNode {
    /// A look at a plan that waits for its jobs; `None` = there is something
    /// to do.
    async fn glance(&self, ctx: &NodeContext) -> Result<Option<NodeOutcome>> {
        let Some(room) = self.crew.find(&ctx.run_id, &self.step_id).filter(|room| room.is_quiet()) else {
            return Ok(None);
        };
        let run = self.deps.runs.get(&ctx.run_id).await?.ok_or_else(|| Error::not_found("run", &ctx.run_id))?;
        let Some(kept) = room.kept(run.epoch) else { return Ok(None) };
        Ok(Some(self.look_again(kept.wake_at, Object::new())))
    }

    /// Run the step again soon, or as soon as a job may start.
    fn look_again(&self, wake_at: Option<DateTime<Utc>>, update: Object) -> NodeOutcome {
        let wake = wake_at.map(|at| (at - Utc::now()).to_std().unwrap_or_default());
        let after = wake.map_or(self.deps.pace.step, |wake| wake.min(self.deps.pace.step));
        NodeOutcome::Again { after, update, scratch: json!(Scratch { watching: true, ..Scratch::default() }) }
    }

    /// The plan to go on with, and job runs of an earlier execution that must
    /// not go on.
    fn record(&self, ctx: &NodeContext, run: &Run) -> Result<(DynamicRecord, Vec<String>)> {
        let new = || (DynamicRecord::new(&self.step_id), Vec::new());
        let Some(stored) = run.dynamic.get(&self.step_id).filter(|r| !r.is_null()) else { return Ok(new()) };
        let mut record: DynamicRecord = DynamicRecord::deserialize(stored)
            .map_err(|e| Error::Internal(format!("step '{}': its stored plan cannot be read: {e}", self.step_id)))?;
        if carrier_core::step::is_replay(ctx) {
            return Ok((record, Vec::new()));
        }
        if record.status == DynamicStatus::Completed {
            // A loop leads here again: new work.
            return Ok(new());
        }
        let leftover = reset_for_retry(&mut record);
        Ok((record, leftover))
    }

    /// What this execution works with; the inner error fails the step. `cast`
    /// is who works in this plan; it is filled when the plan is new.
    async fn scope(&self, ctx: &NodeContext, run: &Run, cast: &mut Cast) -> Result<Result<Scope, String>> {
        let failed = |problem: String| Ok(Err(format!("dynamic step '{}': {problem}", self.step_id)));
        let mut config = self.config.clone();
        if let Err(problem) = config.render_repositories(&ctx.state) {
            return failed(problem);
        }
        if cast.is_empty() && config.asks_for_roles() {
            match config.cast(&self.deps.agents.list().await?, self.owner_id.as_deref(), &ctx.state) {
                Ok(found) => *cast = found,
                Err(problem) => return failed(problem),
            }
        }
        config.assign(cast);
        if config.wants_default() && self.deps.agents.get(DEFAULT_AGENT_ID).await?.is_some() {
            config.offer_default(self.owners_runtime().await?);
        }
        let (mut agents, mut keys) = (Vec::new(), BTreeMap::new());
        for entry in &mut config.agent_pool {
            let id = &entry.agent_id;
            let Some(agent) = self.deps.agents.get(id).await? else {
                return failed(format!("agent '{id}' in the pool does not exist"));
            };
            let unplaced = agent.default_runtime == RuntimeKind::Local && entry.runtime == RuntimeSelection::Default;
            if agent.managed_by.is_some() && unplaced {
                // Nobody has said yet where the shipped agent runs.
                entry.runtime = self.owners_runtime().await?;
            }
            let agent = entry.usage().apply(agent)?;
            keys.insert(id.clone(), self.account(agent.clone()).await?);
            agents.push(agent);
        }
        let request = match &self.request_template {
            Some(template) => render(template, &ctx.state),
            None => ctx.state.get("request").filter(|r| !r.is_null()).map(python_str).unwrap_or_default(),
        };
        Ok(Ok(Scope {
            run_id: ctx.run_id.clone(),
            account: Account::of(run, &self.step_id),
            roster: roster(&config, &agents),
            config,
            request,
            keys,
            fail_on_quota: self.workflow.fail_on_quota,
        }))
    }

    /// Where an agent without a runtime of its own runs.
    async fn owners_runtime(&self) -> Result<RuntimeSelection> {
        match &self.deps.owners {
            Some(owners) => owners.of(self.owner_id.as_deref()).await,
            None => Ok(RuntimeSelection::Default),
        }
    }

    /// Whose quota the agent spends.
    async fn account(&self, mut agent: AgentDefinition) -> Result<String> {
        if let (RuntimeKind::Runner, Some(id)) = (agent.default_runtime, &agent.runner_id) {
            let runner = self.deps.runners.get(id).await?;
            agent.acp_agent = acp_agent(&agent, runner.as_ref());
        }
        Ok(quota_key(&agent))
    }
}

/// Stops looking after the attempts when the execution is dropped: the run
/// was stopped, or another process has it now.
struct Attached<'a> {
    crew: &'a Crew,
    run_id: &'a str,
    step_id: &'a str,
    room: Arc<Room>,
    /// The step only waits, and the agents work on.
    stay: bool,
}

impl Drop for Attached<'_> {
    fn drop(&mut self) {
        if !self.stay {
            self.crew.leave(self.run_id, self.step_id);
        }
    }
}

struct Execution<'a> {
    node: &'a DynamicNode,
    ctx: &'a NodeContext,
    dag: Dag<'a>,
    meta: LlmMetaAgent,
    meta_key: String,
    quota: StepQuota,
    attached: Attached<'a>,
    /// Another process may have looked after the step until now.
    taken_over: bool,
    epoch: u64,
}

impl<'a> Execution<'a> {
    fn new(
        node: &'a DynamicNode,
        ctx: &'a NodeContext,
        scope: &'a Scope,
        run: Run,
        record: DynamicRecord,
        room: Option<Arc<Room>>,
    ) -> Self {
        let (deps, planner) = (&node.deps, &node.deps.planner);
        let provider = scope.config.dispatcher_provider.clone().or_else(|| planner.provider.clone());
        let meta_key = llm_quota_key(provider.as_deref());
        let model = scope.config.dispatcher_model.clone().or_else(|| planner.model.clone());
        let since = run.pause.as_ref().filter(|p| p.step_id == node.step_id).map(|p| p.since);
        let keys = record.limited.keys().cloned().chain(scope.keys.values().cloned()).chain([meta_key.clone()]);
        let queue = deps.queue.clone();
        let quota = StepQuota::new(queue, &ctx.run_id, &node.step_id, scope.fail_on_quota, since, keys);
        let taken_over = room.as_ref().is_none_or(|room| room.kept(run.epoch).is_none());
        let attached = Attached {
            crew: &node.crew,
            run_id: &ctx.run_id,
            step_id: &node.step_id,
            room: room.unwrap_or_else(|| node.crew.open(&ctx.run_id, &node.step_id)),
            stay: false,
        };
        Self {
            node,
            ctx,
            dag: Dag::new(scope, record),
            meta: LlmMetaAgent { llms: Arc::clone(&planner.llms), provider, model },
            meta_key,
            quota,
            attached,
            taken_over,
            epoch: run.epoch,
        }
    }

    async fn run(mut self, resume: Option<Resume>, scratch: Scratch) -> Result<NodeOutcome> {
        let mut update = Object::new();
        let mut resolution = None;
        match resume {
            Some(Resume::Decision(verdict)) => {
                update = self.remembered(&verdict);
                resolution = Some(Resolution { decisions: scratch.decisions, verdict });
            }
            Some(Resume::QuotaAvailable) => self.dag.lift_limits(),
            None => {}
            Some(_) => {
                let step = &self.ctx.node;
                return Err(Error::Internal(format!("step '{step}' waits for a decision, not for this answer")));
            }
        }
        self.take_up().await?;
        loop {
            let events = self.attached.room.take();
            let next = {
                let mut pass = Pass {
                    dag: &mut self.dag,
                    meta: &self.meta,
                    meta_key: &self.meta_key,
                    quota: &mut self.quota,
                    limits: &self.node.deps.limits,
                    ledger: &self.node.crew.ledger,
                    retry: self.node.deps.pace.retry,
                };
                pass.run(events, resolution.take()).await
            };
            // First of all, and after an error, too: what it asks for must
            // not happen without a trace, nor what happened be forgotten.
            self.save().await?;
            self.carry_out().await?;
            match next? {
                Next::Watch => return Ok(self.watch_on(update)),
                Next::Over => return self.over(update).await,
                Next::Gate => return Ok(self.gate(update).await),
                Next::Park(pause) => return Ok(Waiting::Quota(*pause).suspend_with(update, Some(json!({})))),
                Next::ParkJobs => {
                    if let Some(pause) = self.park().await? {
                        return Ok(Waiting::Quota(pause).suspend_with(update, Some(json!({}))));
                    }
                }
            }
        }
    }

    /// The approvals of the state with this one.
    fn remembered(&self, verdict: &Verdict) -> Object {
        let mut history = self.ctx.state.get(HISTORY).and_then(Value::as_array).cloned().unwrap_or_default();
        history.push(approval_entry(&self.ctx.node, verdict));
        Object::from_iter([(HISTORY.to_owned(), history.into())])
    }

    /// Go on with what an earlier execution left.
    async fn take_up(&mut self) -> Result<()> {
        if self.dag.record.status.is_over() {
            return Ok(());
        }
        let running: Vec<String> = self.dag.record.running().map(|j| j.id.clone()).collect();
        for job_id in running {
            match self.dag.relaunch(&job_id) {
                Some(launch) => self.watch(&launch).await?,
                None => {
                    // Written before job runs had their ids in advance.
                    let attempt = self.dag.record.job(&job_id).and_then(|j| j.last()).map_or(0, |a| a.n);
                    self.dag.ingest(JobEvent { job_id, attempt, news: News::Lost });
                }
            }
        }
        if self.taken_over {
            // Those it had decided to stop, but may not have stopped.
            let last = self.dag.record.jobs.iter().filter_map(|j| j.last());
            let cancelled = last.filter(|a| a.status == AttemptStatus::Cancelled);
            let children: Vec<String> = cancelled.filter_map(|a| a.child_run_id.clone()).collect();
            for child in children {
                self.node.crew.stop(&self.attached.room, &child).await?;
            }
        }
        Ok(())
    }

    async fn watch(&self, launch: &Launch) -> Result<()> {
        let mut task = JobTask::new(self.dag.scope, &self.node.workflow, launch)?;
        task.checkpoint = self.node.crew.checkpoint(&launch.job, launch.attempt).await?;
        task.since = self.quota.since();
        self.node.crew.watch(&self.attached.room, task);
        Ok(())
    }

    async fn carry_out(&mut self) -> Result<()> {
        let orders = std::mem::take(&mut self.dag.orders);
        for news in &orders.quota {
            match news {
                QuotaNews::Hit(key, limit) => drop(self.quota.hit(key, limit).await?),
                QuotaNews::Done { key, answered } => self.quota.done(key, *answered).await?,
            }
        }
        for child in &orders.stops {
            self.node.crew.stop(&self.attached.room, child).await?;
        }
        for letter in &orders.letters {
            self.node.crew.deliver(letter).await?;
        }
        for launch in &orders.launches {
            self.watch(launch).await?;
        }
        let mut needed = self.dag.keys_in_use();
        needed.extend(self.dag.spent_keys());
        needed.insert(self.meta_key.clone());
        self.quota.keep_only(&needed).await
    }

    // ── the stored record ───────────────────────────────────────────────

    async fn save(&self) -> Result<()> {
        let record = masker().mask_known(json!(self.dag.record));
        let run = self.current_run().await?;
        self.write(&run, record).await
    }

    /// The run, as long as this execution is the one in charge of it.
    async fn current_run(&self) -> Result<Run> {
        let id = &self.ctx.run_id;
        let run = self.node.deps.runs.get(id).await?.ok_or_else(|| Error::not_found("run", id))?;
        if run.epoch != self.epoch {
            let step = &self.ctx.node;
            return Err(Error::Conflict(format!("step '{step}': run '{id}' was taken over by another execution")));
        }
        Ok(run)
    }

    async fn write(&self, run: &Run, record: Value) -> Result<()> {
        let mut fields = Object::new();
        if run.dynamic.get(&self.ctx.node) != Some(&record) {
            fields.insert(format!("dynamic.{}", self.ctx.node), record);
        }
        let pause = self.pause();
        let ours = run.pause.as_ref().is_none_or(|p| p.step_id == self.ctx.node);
        if ours && run.pause != pause {
            fields.insert("pause".into(), json!(pause));
        }
        if !fields.is_empty() {
            self.node.deps.runs.patch(&run.id, fields).await?;
        }
        Ok(())
    }

    /// Tells people about jobs that wait for quota while others work.
    fn pause(&self) -> Option<RunPause> {
        let waiting = self.dag.waiting_for_quota();
        let (first, resume_at) = waiting.iter().find_map(|j| Some((*j, j.resume_at?)))?;
        let limit = first.attempts.iter().rev().find_map(|a| a.usage_limit.as_ref());
        let told = |key: &str| limit.and_then(|l| l.get(key)).and_then(Value::as_str);
        Some(RunPause {
            reason: "usage_limit".into(),
            step_id: self.ctx.node.clone(),
            key: Some(self.dag.scope.quota_key(&first.agent_id)),
            job_ids: waiting.iter().map(|j| j.id.clone()).collect(),
            agent_id: Some(first.agent_id.clone()),
            message: told("message").unwrap_or_default().to_owned(),
            resets_at: told("resets_at").and_then(|at| at.parse().ok()),
            resume_at,
            since: waiting.iter().filter_map(|j| j.limit_since.or(j.resume_at)).min().unwrap_or(resume_at),
            waits: first.limit_waits,
        })
    }

    // ── waiting ─────────────────────────────────────────────────────────

    fn watch_on(mut self, update: Object) -> NodeOutcome {
        self.attached.stay = true;
        let wake_at = self.dag.wake_at().into_iter().chain(self.dag.record.meta_retry_at).min();
        self.attached.room.keep(Kept { epoch: self.epoch, wake_at });
        self.node.look_again(wake_at, update)
    }

    /// Queue for every account the jobs wait for. `None`: one has quota.
    async fn park(&mut self) -> Result<Option<RunPause>> {
        let mut pauses = Vec::new();
        for key in self.dag.spent_keys() {
            match self.quota.admit(&key).await? {
                Entry::Open => {}
                Entry::Queued(pause) => pauses.push(*pause),
                Entry::Refused(message) => {
                    self.dag.fail(message);
                    return Ok(None);
                }
            }
        }
        let spent: BTreeSet<&str> = pauses.iter().filter_map(|p| p.key.as_deref()).collect();
        let shared = |key: &String| !spent.contains(key.as_str());
        if self.dag.spent_keys().iter().any(shared) {
            self.dag.lift_limits();
            return Ok(None);
        }
        let first = pauses.into_iter().min_by_key(|p| p.resume_at);
        Ok(first.map(|pause| match self.pause() {
            Some(jobs) => RunPause { resume_at: pause.resume_at, key: pause.key, ..jobs },
            None => pause,
        }))
    }

    async fn gate(mut self, mut update: Object) -> NodeOutcome {
        let record = &self.dag.record;
        let open: Vec<_> = record.open_decisions().collect();
        let plan: Vec<String> = open.iter().map(|d| format!("[{}] {}", d.kind.name(), d.summary)).collect();
        let payload = json!({
            "type": "dynamic_approval",
            "step_id": self.ctx.node,
            "automation": self.dag.scope.config.automation,
            "decisions": open,
            "plan": plan.join("\n"),
        });
        let payload = masker().mask_known(payload).as_object().cloned().unwrap_or_default();
        let decisions: Vec<String> = open.iter().map(|d| d.id.clone()).collect();
        // Every gate of a visit is a message of its own, and a gate shown
        // again after a crash is not: so its decisions name it.
        let gate = decisions.first().and_then(|id| u32::from_str_radix(id.get(..8)?, 16).ok());
        let at = Suspension { visit: gate.unwrap_or(self.ctx.visit), replayed: true, ..Suspension::of(self.ctx) };
        update.extend(self.node.deps.notifier.decisions(at, &self.node.chat, &payload).await);
        self.attached.stay = true;
        Waiting::Approval { payload, rejection_continues: true }
            .suspend_with(update, Some(json!(Scratch { decisions, watching: false })))
    }

    async fn over(mut self, mut update: Object) -> Result<NodeOutcome> {
        self.quota.keep_only(&BTreeSet::new()).await?;
        let record = &self.dag.record;
        let mut result = result_of(record);
        let scope = self.dag.scope;
        let used = self.node.crew.ledger.used(&scope.account.subject).await?;
        result.extend(used.fields(scope.config.limits.token_budget));
        update.extend(lifted_outputs(&self.node.output_mapping, &result));
        update.insert(self.node.output_key.clone(), result.into());
        if record.status == DynamicStatus::Failed {
            let error = record.error.clone().unwrap_or_else(|| "the dynamic step failed".into());
            return Ok(failed(update, error));
        }
        Ok(NodeOutcome::Done(update))
    }
}
