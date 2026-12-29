//! Counts what every attempt of an agent used.

use std::time::Duration;

use carrier_core::live::LIVE_TOKEN_USAGE;
use carrier_core::model::{AgentDefinition, Run, RunKind, RuntimeKind};
use carrier_core::ports::{team_of_run, UsageCount, UsageKey, UsageKind, UsageRecord};
use carrier_core::{json, Object, Result, Value};

use super::executor::{AgentCall, AgentExecutor, Answer};
use crate::failure::AgentError;
use crate::model::{AgentTaskRecord, TaskStatus};
use crate::tokens::Tokens;

/// Runtimes a run was counted for, so that it counts once for each.
const RUNTIMES: &str = "usage:runtime";
/// The last report of a step's agent that was counted.
const REPORTS: &str = "usage:report";
const REMEMBERED: Duration = Duration::from_secs(30 * 24 * 3600);

fn count(n: u64) -> i64 {
    i64::try_from(n).unwrap_or(i64::MAX)
}

pub(super) fn outcome(result: &Result<Answer, AgentError>) -> &'static str {
    match result {
        Ok(Answer::Questions { .. }) => "asked",
        Ok(_) => "succeeded",
        Err(AgentError::Limited { .. }) => "limited",
        Err(AgentError::Cancelled) => "cancelled",
        Err(_) => "failed",
    }
}

impl AgentExecutor {
    /// Count an attempt that is over. `output`: what it said it used. Work
    /// never fails because it could not be counted.
    pub(super) async fn meter(
        &self,
        call: &AgentCall<'_>,
        record: &AgentTaskRecord,
        output: Option<Tokens>,
        outcome: &'static str,
    ) {
        match self.usage_of(call, record, output, outcome).await {
            Ok(usage) => self.desk.usage.record(usage).await,
            Err(error) => tracing::warn!(run = call.run_id, step = call.step_id, %error, "could not count an agent"),
        }
    }

    async fn usage_of(
        &self,
        call: &AgentCall<'_>,
        record: &AgentTaskRecord,
        output: Option<Tokens>,
        outcome: &'static str,
    ) -> Result<UsageRecord> {
        let run = self.desk.runs.get(call.run_id).await?;
        let reported = self.reported(call, run.as_ref()).await?;
        // Both are totals of the attempt. Not every end has an output, and a
        // process that took over may have seen the last turns only.
        let tokens = output.into_iter().chain(reported).max_by_key(Tokens::total).unwrap_or_default();
        let root = match run {
            // A job works for the run of its dynamic step.
            Some(Run { kind: RunKind::Job, parent_run_id: Some(parent), .. }) => self.desk.runs.get(&parent).await?,
            run => run,
        };
        let limited = outcome == "failed" && record.status == TaskStatus::Limited;
        let mut key = UsageKey {
            kind: UsageKind::Agent,
            workflow_id: Some(call.workflow.id.clone()).filter(|id| !id.is_empty()),
            agent_id: Some(call.config.agent_id.clone()),
            user_id: root.as_ref().and_then(|run| run.started_by.clone()),
            team_id: root.as_ref().and_then(team_of_run),
            outcome: Some(if limited { "limited" } else { outcome }.to_owned()),
            ..UsageKey::default()
        };
        // Neither is known any more once the agent was deleted.
        if let Ok(agent) = self.agent(call).await {
            self.place(&mut key, &agent, record).await?;
        }
        let run_id = root.as_ref().map_or(call.run_id, |run| &run.id);
        let place = json!([run_id, key.runtime, key.pool_id.as_ref().or(key.runner_id.as_ref())]).to_string();
        let is_first = self.desk.values.set_once(RUNTIMES, &place, Value::Bool(true), Some(REMEMBERED)).await?;
        let count = UsageCount {
            runs: i64::from(is_first),
            input_tokens: count(tokens.input),
            cached_input_tokens: count(tokens.cached_input),
            output_tokens: count(tokens.output),
            ..UsageCount::once()
        };
        Ok(UsageRecord::now(key, count))
    }

    /// Where the agent ran.
    pub(super) async fn place(
        &self,
        key: &mut UsageKey,
        agent: &AgentDefinition,
        record: &AgentTaskRecord,
    ) -> Result<()> {
        key.runtime = json!(agent.default_runtime).as_str().map(str::to_owned);
        match agent.default_runtime {
            RuntimeKind::Runner => key.runner_id.clone_from(&agent.runner_id),
            RuntimeKind::Pool => {
                key.pool_id.clone_from(&agent.pool_id);
                key.member_id.clone_from(&record.pool.member);
                if let Some(member) = &record.pool.member {
                    key.runner_id = self.agents.get(member).await?.and_then(|member| member.runner_id);
                }
            }
            RuntimeKind::Local | RuntimeKind::Docker | RuntimeKind::K8s => {}
        }
        Ok(())
    }

    /// What the agent reported while it worked, unless an earlier attempt of
    /// the step left it there and it was counted then.
    async fn reported(&self, call: &AgentCall<'_>, run: Option<&Run>) -> Result<Option<Tokens>> {
        let Some(shown) = run.and_then(|run| live(&run.state, call.step_id)) else { return Ok(None) };
        let place = json!([call.run_id, call.step_id]).to_string();
        let counted = self.desk.values.get(REPORTS, &place).await?;
        if counted.as_ref() == Some(shown) {
            return Ok(None);
        }
        self.desk.values.set(REPORTS, &place, shown.clone(), Some(REMEMBERED)).await?;
        Ok(Tokens::read(shown))
    }
}

fn live<'a>(state: &'a Object, step: &str) -> Option<&'a Value> {
    state.get(&format!("{LIVE_TOKEN_USAGE}{step}")).filter(|shown| !shown.is_null())
}
