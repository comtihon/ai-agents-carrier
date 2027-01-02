use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use carrier_core::model::{AgentDefinition, AgentProtocol, BrainAccess, RuntimeKind, WorkflowDefinition, WorkflowRef};
use carrier_core::ports::{AgentTask, Launched, Repository, SecretSource};
use carrier_core::{Error, Object, Result, Value};
use chrono::{DateTime, Utc};
use tokio_util::sync::CancellationToken;

use super::metering::outcome;
use super::{task, AgentConfig};
use crate::acp::prompt::task_text;
use crate::concurrency::acp_agent;
use crate::failure::AgentError;
use crate::limits::{classify, quota_key, UsageLimit};
use crate::model::{edit, AgentLimit, AgentTaskRecord, Runner, TaskStatus};
use crate::outcome::{OutputPolicy, Verdict};
use crate::ports::{GitHubTokens, GitServers, SharedMemory};
use crate::progress::Notes;
use crate::runners::RunnerHub;
use crate::runtimes::{final_output, Desk, LaunchOptions, OnStart, Runtimes};
use crate::setup::access::AccessMap;
use crate::setup::{AgentSetup, Registry, SetupContext, Sources};
use crate::tokens::Tokens;

/// What an agent works for: the parts of its workflow that matter to it.
#[derive(Debug, Clone, Default)]
pub struct WorkflowScope {
    pub id: String,
    /// More than the id, which a later workflow may have as well.
    pub reference: Option<WorkflowRef>,
    pub team_id: Option<String>,
    pub use_meta_llm: bool,
    pub fail_on_quota: bool,
    pub brain_access: BrainAccess,
    pub brain_write_prefixes: Vec<String>,
    /// Its steps may name the brain of another team: only administrators of
    /// gbrain can save such a workflow.
    pub is_gbrains: bool,
}

impl WorkflowScope {
    pub fn of(workflow: &WorkflowDefinition) -> Self {
        Self {
            id: workflow.id.clone(),
            reference: Some(workflow.into()),
            team_id: workflow.ownership.team_id.clone(),
            use_meta_llm: workflow.use_meta_llm,
            fail_on_quota: workflow.fail_on_quota,
            brain_access: workflow.brain_access,
            brain_write_prefixes: workflow.brain_write_prefixes.clone(),
            is_gbrains: workflow.integration.as_deref() == Some("gbrain"),
        }
    }
}

/// How this execution relates to earlier ones. The default is a first start.
#[derive(Debug, Clone, Default)]
pub struct Origin {
    /// The process died or the run stopped while the agent worked: attach to
    /// the attempt it left, or take its result.
    pub recovered: bool,
    /// Where an earlier attempt stopped, as [`Answer::Questions`] gave it.
    pub checkpoint: Option<Value>,
    /// Answers to its questions.
    pub answers: Option<Value>,
    /// It waited for its runtime's quota, which is back.
    pub quota_restored: bool,
    /// When it first waited; orders the runtime's queue.
    pub since: Option<DateTime<Utc>>,
}

/// One use of an agent: by an agent step, or by a job of a dynamic step.
#[derive(Clone)]
pub struct AgentCall<'a> {
    pub run_id: &'a str,
    pub step_id: &'a str,
    /// Names this use; see [`super::new_task_id`]. Commit it before the first
    /// call and pass the same one until the use has ended, through waits,
    /// questions and restarts: an agent started for it is then found again
    /// instead of started twice.
    pub task_id: &'a str,
    /// The step's visit in the run, from 1. Only tells the agent what it did
    /// in an earlier one.
    pub visit: u32,
    pub workflow: &'a WorkflowScope,
    pub config: &'a AgentConfig,
    pub policy: &'a OutputPolicy,
    pub state: &'a Object,
    pub origin: Origin,
    /// Limits of the agent's MCP servers besides the config's, which is the
    /// outermost.
    pub mcp_access: Vec<AccessMap>,
    /// Source id → operations granted on top of the agent's add-ons. The
    /// caller has checked them.
    pub data_sources: BTreeMap<String, Vec<String>>,
}

/// How an agent's work ended, when it did not fail.
#[derive(Debug, Clone, PartialEq)]
pub enum Answer {
    /// The state update.
    Done(Object),
    /// It needs answers first; call again with them and the checkpoint.
    Questions { questions: Vec<String>, checkpoint: Option<Value> },
    /// It works on alone and reports its output later; see
    /// [`AgentExecutor::conclude`].
    Detached { agent_url: String },
    /// It works, or waits for its turn or its machine. Make the same call
    /// again after `after` and hold nothing until then.
    Again { after: Duration },
}

/// What agents are given, besides what a [`Desk`] has.
#[derive(Clone)]
pub struct Provisions {
    pub registry: Arc<Registry>,
    pub secrets: Arc<dyn SecretSource>,
    pub github: Arc<dyn GitHubTokens>,
    pub git: Arc<dyn GitServers>,
    pub memory: Arc<dyn SharedMemory>,
}

/// Runs agents, wherever they live.
#[derive(Clone)]
pub struct AgentExecutor {
    pub desk: Desk,
    /// Unfiltered: who may use an agent is decided when a workflow is saved.
    pub agents: Arc<dyn Repository<AgentDefinition>>,
    pub runners: Arc<dyn Repository<Runner>>,
    pub hub: Arc<RunnerHub>,
    pub runtimes: Runtimes,
    pub provisions: Provisions,
}

impl AgentExecutor {
    /// The agent as this use configures it.
    pub(super) async fn agent(&self, call: &AgentCall<'_>) -> Result<AgentDefinition> {
        let (step, id) = (call.step_id, &call.config.agent_id);
        let agent = self.agents.get(id).await?.ok_or_else(|| {
            Error::Invalid(format!(
                "[step '{step}'] AgentDefinition '{id}' not found. Register the agent via POST /api/v1/agents before \
                 using it in a workflow."
            ))
        })?;
        self.used(call, agent).await
    }

    async fn used(&self, call: &AgentCall<'_>, agent: AgentDefinition) -> Result<AgentDefinition> {
        let (step, id) = (call.step_id, &call.config.agent_id);
        let used = call.config.rendered_use(call.state).apply(agent);
        let mut agent = used.map_err(|e| Error::Invalid(format!("[step '{step}'] {e}")))?;
        let connected = matches!(agent.default_runtime, RuntimeKind::Runner | RuntimeKind::Pool);
        if connected && agent.protocol != AgentProtocol::Acp {
            let message = format!("[step '{step}'] agent '{id}' runs on a runner and must use protocol 'acp'");
            return Err(Error::Invalid(message));
        }
        if agent.default_runtime == RuntimeKind::Runner {
            // Its quota and its slots are those of the machine's agent.
            let runner = self.runner(&agent).await?;
            agent.acp_agent = acp_agent(&agent, runner.as_ref());
        }
        Ok(agent)
    }

    async fn runner(&self, agent: &AgentDefinition) -> Result<Option<Runner>> {
        match agent.runner_id.as_ref().filter(|_| agent.default_runtime == RuntimeKind::Runner) {
            Some(id) => self.runners.get(id).await,
            None => Ok(None),
        }
    }

    /// Let the agent do its work and read its answer.
    /// [`AgentError::Limited`] when an account it uses is out of quota.
    pub async fn execute(&self, call: &AgentCall<'_>, cancel: &CancellationToken) -> Result<Answer, AgentError> {
        let agent = self.agent(call).await?;
        self.execute_as(call, agent, cancel).await
    }

    /// Like [`Self::execute`] with an agent that is not stored as it is, or
    /// not at all.
    pub async fn execute_with(
        &self,
        call: &AgentCall<'_>,
        agent: AgentDefinition,
        cancel: &CancellationToken,
    ) -> Result<Answer, AgentError> {
        let agent = self.used(call, agent).await?;
        self.execute_as(call, agent, cancel).await
    }

    pub(super) async fn execute_as(
        &self,
        call: &AgentCall<'_>,
        agent: AgentDefinition,
        cancel: &CancellationToken,
    ) -> Result<Answer, AgentError> {
        let result = self.attempt(call, &agent, cancel).await;
        match result {
            Err(_) if cancel.is_cancelled() => Err(AgentError::Cancelled),
            Err(error) => Err(self.recognize_limit(&agent, error).await),
            answer => answer,
        }
    }

    async fn attempt(
        &self,
        call: &AgentCall<'_>,
        agent: &AgentDefinition,
        cancel: &CancellationToken,
    ) -> Result<Answer, AgentError> {
        let tasks = &*self.desk.tasks;
        let attempts = task::attempts(tasks, call).await?;
        let last = task::latest(call, &attempts);
        if let Some(last) = last.filter(|last| task::is_open(last)) {
            let earlier = attempts.iter().filter(|record| record.id != last.id).collect::<Vec<_>>();
            return self.go_on(call, agent, last, &earlier, cancel).await;
        }
        if let Some(done) = last.filter(|last| call.origin.recovered && last.status == TaskStatus::Finished) {
            // Cut off between acting on it and saying so.
            return self.read(call, done, final_output(&done.outputs).unwrap_or_default()).await;
        }
        let record = task::new_attempt(call, last, &task::input(call, &attempts));
        // Fails when another execution of the step was faster.
        tasks.insert(&record).await?;
        let earlier = attempts.iter().collect::<Vec<_>>();
        self.launch(call, agent, &record, &earlier, cancel).await
    }

    /// Take up an attempt an earlier execution began.
    async fn go_on(
        &self,
        call: &AgentCall<'_>,
        agent: &AgentDefinition,
        record: &AgentTaskRecord,
        earlier: &[&AgentTaskRecord],
        cancel: &CancellationToken,
    ) -> Result<Answer, AgentError> {
        let task = Self::task(call, agent, record, AgentSetup::default());
        let seen = self.runtimes.get(agent.default_runtime)?.look(task, cancel.clone()).await;
        match seen.transpose() {
            Some(ended) => self.settle(call, record, ended, cancel).await,
            None if record.status == TaskStatus::Working => self.launch(call, agent, record, earlier, cancel).await,
            None => {
                let output = final_output(&record.outputs).unwrap_or_default();
                let used = Tokens::of_output(&output);
                let result = self.read(call, record, output).await;
                self.close(call, record, used, outcome(&result)).await?;
                result
            }
        }
    }

    async fn launch(
        &self,
        call: &AgentCall<'_>,
        agent: &AgentDefinition,
        record: &AgentTaskRecord,
        earlier: &[&AgentTaskRecord],
        cancel: &CancellationToken,
    ) -> Result<Answer, AgentError> {
        let notes = Notes::new(Arc::clone(&self.desk.runs), call.run_id, call.step_id);
        let checkpoint = match agent.protocol {
            AgentProtocol::Acp => task::checkpoint(call, earlier, &notes).await,
            AgentProtocol::HttpPoll => None,
        };
        let workspace_run = checkpoint.as_ref().and_then(|c| c.workspace_run_id.clone());
        let images = call.config.image_refs(call.state)?;
        if !images.is_empty() && agent.protocol != AgentProtocol::Acp {
            let message = format!("[step '{}'] only ACP agents can be shown pictures", call.step_id);
            return Err(Error::Invalid(message).into());
        }
        let setup = self.setup(call, agent, workspace_run).await?;
        let mut task = Self::task(call, agent, record, setup);
        task.resume_from = checkpoint.map(|c| carrier_core::json!(c));
        let launched = self.runtimes.get(agent.default_runtime)?.launch(task, cancel.clone()).await;
        self.settle(call, record, launched, cancel).await
    }

    /// Act on what a runtime says about an attempt.
    async fn settle(
        &self,
        call: &AgentCall<'_>,
        record: &AgentTaskRecord,
        launched: Result<Launched>,
        cancel: &CancellationToken,
    ) -> Result<Answer, AgentError> {
        let used = match &launched {
            Ok(Launched::Finished(output)) => Tokens::of_output(&output.fields),
            _ => None,
        };
        let result = match launched {
            Ok(Launched::Again { after }) => return Ok(Answer::Again { after }),
            Ok(Launched::Detached { agent_url }) => return Ok(Answer::Detached { agent_url }),
            // The agent works on, for whoever takes over.
            Err(error) if cancel.is_cancelled() => return Err(error.into()),
            Ok(Launched::Finished(output)) => self.read(call, record, output.fields).await,
            Ok(Launched::Question { questions, resume_from }) => {
                Ok(Answer::Questions { questions, checkpoint: Some(resume_from) })
            }
            Err(error) => Err(error.into()),
        };
        if let Err(error) = self.desk.grants.revoke_scope(&record.id).await {
            tracing::warn!(task = record.id, %error, "could not revoke the grants of an agent task");
        }
        self.close(call, record, used, outcome(&result)).await?;
        result
    }

    /// The step has acted on the attempt: another try starts a new one. Whoever
    /// closes it counts what it used.
    async fn close(
        &self,
        call: &AgentCall<'_>,
        record: &AgentTaskRecord,
        used: Option<Tokens>,
        outcome: &'static str,
    ) -> Result<()> {
        let mut was_open = false;
        let change = |record: &mut AgentTaskRecord| {
            was_open = !std::mem::replace(&mut record.closed, true);
            was_open
        };
        let closed = edit(&*self.desk.tasks, &record.id, change).await?;
        if let Some(record) = closed.filter(|_| was_open) {
            self.meter(call, &record, used, outcome).await;
        }
        Ok(())
    }

    /// Whether the agent has the task of `call` already, so that nothing it
    /// had to wait for before matters any more.
    pub(super) async fn is_at_work(&self, call: &AgentCall<'_>) -> Result<bool> {
        let attempts = task::attempts(&*self.desk.tasks, call).await?;
        let last = task::latest(call, &attempts).filter(|last| task::is_open(last));
        Ok(last.is_some_and(|r| r.status != TaskStatus::Working || r.acp.is_some() || r.agent_url.is_some()))
    }

    /// Give up the places the task of `call` has in the queues of its agent and
    /// its runtime.
    pub(super) async fn leave_queue(&self, call: &AgentCall<'_>) -> Result<()> {
        let attempts = task::attempts(&*self.desk.tasks, call).await?;
        let Some(last) = task::latest(call, &attempts).filter(|last| task::is_open(last)) else { return Ok(()) };
        for key in last.slot_keys() {
            self.desk.slots.release(key, &last.id).await?;
        }
        self.desk.forget_wait(last).await
    }

    fn task(call: &AgentCall<'_>, agent: &AgentDefinition, record: &AgentTaskRecord, setup: AgentSetup) -> AgentTask {
        AgentTask {
            run_id: call.run_id.to_owned(),
            step_id: call.step_id.to_owned(),
            agent: agent.clone(),
            prompt: task_text(&record.input),
            system_prompt: setup.system_prompt.clone(),
            mcp_servers: Vec::new(),
            env: setup.env_vars.clone().into_iter().collect(),
            resume_from: None,
            options: Self::options(call, record, setup).into_options(),
        }
    }

    async fn setup(
        &self,
        call: &AgentCall<'_>,
        agent: &AgentDefinition,
        workspace_run: Option<String>,
    ) -> Result<AgentSetup> {
        let (config, workflow) = (call.config, call.workflow);
        let ctx = SetupContext {
            compression: config.compression_level,
            env_vars: config.env_vars.clone(),
            mcp_access: config.access()?.into_iter().chain(call.mcp_access.iter().cloned()).collect(),
            github_repositories: config.github_repositories.clone(),
            github_read_only: config.github_read_only,
            github_fallback_app: config.github_fallback_app.clone(),
            workflow: workflow.reference.clone(),
            data_sources: call.data_sources.clone(),
            brain_access: workflow.brain_access,
            brain_write_prefixes: config
                .brain_prefixes(call.state)
                .unwrap_or_else(|| workflow.brain_write_prefixes.clone()),
            team_id: workflow.team_id.clone(),
            brain_team: config.brain_team(call.state).filter(|_| workflow.is_gbrains),
            workspace_run_id: workspace_run.unwrap_or_else(|| call.run_id.to_owned()),
            project_id: call.state.get("project_id").and_then(Value::as_str).unwrap_or_default().to_owned(),
            is_conversation: false,
        };
        AgentSetup::build(agent, &ctx, call.policy, self.sources()).await
    }

    pub(crate) fn sources(&self) -> Sources<'_> {
        Sources {
            registry: &self.provisions.registry,
            secrets: &*self.provisions.secrets,
            grants: &*self.desk.grants,
            github: &*self.provisions.github,
            git: &*self.provisions.git,
            memory: &*self.provisions.memory,
        }
    }

    fn options(call: &AgentCall<'_>, record: &AgentTaskRecord, setup: AgentSetup) -> LaunchOptions {
        let (config, workflow) = (call.config, call.workflow);
        let on_start = config.on_start_publish.clone();
        LaunchOptions {
            task_id: record.id.clone(),
            workflow_id: workflow.id.clone(),
            team_id: workflow.team_id.clone(),
            setup,
            input: record.input.clone(),
            expected: call.policy.fields().map(str::to_owned).collect(),
            use_meta_llm: workflow.use_meta_llm,
            recovered: call.origin.recovered,
            since: call.origin.since,
            images: config.image_refs(call.state).unwrap_or_default(),
            on_start: on_start.map(|spec| OnStart { spec, state: call.state.clone() }),
            volume: config.volume(),
            health_timeout: config.health_timeout,
        }
    }

    /// Read what a detached agent reported for its last task in this step.
    pub async fn conclude(&self, call: &AgentCall<'_>, output: Object) -> Result<Answer, AgentError> {
        let attempts = task::attempts(&*self.desk.tasks, call).await?;
        let last = task::latest(call, &attempts).cloned();
        let record = last.unwrap_or_else(|| task::new_attempt(call, None, &Object::new()));
        self.set_status(&record.id, TaskStatus::Finished).await?;
        let used = Tokens::of_output(&output);
        let result = self.read(call, &record, output).await;
        self.close(call, &record, used, outcome(&result)).await?;
        result
    }

    async fn read(&self, call: &AgentCall<'_>, record: &AgentTaskRecord, output: Object) -> Result<Answer, AgentError> {
        let asked = match self.unanswered(call.run_id).await? {
            Some(question) => Verdict::Questions(vec![question]),
            None => {
                let judge = call.workflow.use_meta_llm.then_some(&self.desk.judge);
                call.policy.read(output, &Value::Object(record.input.clone()), judge).await?
            }
        };
        match asked {
            Verdict::Done(update) => Ok(Answer::Done(update)),
            Verdict::Questions(questions) => {
                // Not a result: run again with the answers.
                self.set_status(&record.id, TaskStatus::Limited).await?;
                Ok(Answer::Questions { questions, checkpoint: None })
            }
        }
    }

    async fn set_status(&self, task_id: &str, status: TaskStatus) -> Result<()> {
        let change = |record: &mut AgentTaskRecord| {
            record.status = status;
            true
        };
        edit(&*self.desk.tasks, task_id, change).await.map(drop)
    }

    /// The question an agent asked over the HTTP protocol without getting an
    /// answer in time. Whatever it answered is a guess.
    async fn unanswered(&self, run_id: &str) -> Result<Option<String>> {
        let run = self.desk.runs.get(run_id).await?;
        let Some(asked) = run.and_then(|r| r.state.get(crate::callbacks::QUESTION).cloned()).filter(|q| !q.is_null())
        else {
            return Ok(None);
        };
        self.desk.runs.unset_state(run_id, &[crate::callbacks::QUESTION.to_owned()]).await?;
        let question = asked.get("question").unwrap_or(&asked);
        Ok(Some(carrier_expr::python_str(question)))
    }

    /// An error that says an account is out of quota, as [`AgentError::Limited`].
    async fn recognize_limit(&self, agent: &AgentDefinition, error: AgentError) -> AgentError {
        let runner = self.runner(agent).await.ok().flatten();
        let tz = runner.as_ref().and_then(|r| r.tz.as_deref());
        let (now, policy) = (Utc::now(), &self.desk.limits);
        let limit = match &error {
            AgentError::Other(error) => UsageLimit::of_error(error, tz, now, policy),
            AgentError::Unmet(unmet) if !unmet.rejected => classify(&unmet.message, tz, now, policy),
            _ => None,
        };
        let Some(limit) = limit else { return error };
        let told = matches!(error, AgentError::Other(Error::Exhausted(_)));
        if let (false, Some(runner), Some(name)) = (told, &runner, &agent.acp_agent) {
            // It only said so in its answer; the machine does not know yet.
            if let Err(error) = self.hub.set_limit(&runner.id, name, Some(AgentLimit::of(&limit, now))).await {
                tracing::warn!(runner = runner.id, %error, "could not store the limit of an agent");
            }
        }
        AgentError::Limited { key: quota_key(agent), limit: Box::new(limit) }
    }
}
