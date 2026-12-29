use carrier_core::model::RunPause;
use carrier_core::Error;
use tokio_util::sync::CancellationToken;

use super::{AgentCall, AgentExecutor, Answer};
use crate::failure::AgentError;
use crate::limits::quota_key;
use crate::quota::{Admission, Claim, QuotaQueue};

/// What came of a call that respects the queue of its runtime.
#[derive(Debug, Clone, PartialEq)]
pub enum Queued {
    Answer(Answer),
    /// The runtime is out of quota: call again when the queue says so.
    Wait(Box<RunPause>),
}

/// Runs agents through the quota queue of their runtime: a step waits its turn
/// there, holding nothing, or fails with `fail_on_quota`.
#[derive(Clone)]
pub struct QueuedExecutor {
    pub agents: AgentExecutor,
    pub queue: QuotaQueue,
}

impl QueuedExecutor {
    /// `before`: what the step waited for until now, if it did.
    pub async fn execute(
        &self,
        call: &AgentCall<'_>,
        before: Option<&RunPause>,
        cancel: &CancellationToken,
    ) -> Result<Queued, AgentError> {
        let agent = self.agents.agent(call).await?;
        let key = quota_key(&agent);
        let claim = Claim {
            key: &key,
            run_id: call.run_id,
            step_id: call.step_id,
            since: call.origin.since,
            fail_on_quota: call.workflow.fail_on_quota,
        };
        let wait = |mut pause: Box<RunPause>| {
            pause.agent_id = Some(call.config.agent_id.clone());
            pause.waits = before.map_or(0, |b| b.waits) + 1;
            if let Some(before) = before {
                pause.since = before.since;
            }
            Ok(Queued::Wait(pause))
        };
        let refused = |message| Err(Error::Exhausted(message).into());
        if !self.agents.is_at_work(call).await? {
            let admission = self.queue.admit(claim).await?;
            if !matches!(admission, Admission::Proceed) {
                // Others may use its turn meanwhile.
                self.agents.leave_queue(call).await?;
            }
            match admission {
                Admission::Proceed => {}
                Admission::Wait(pause) => return wait(pause),
                Admission::Refused(message) => return refused(message),
            }
        }
        let done = |answered| self.queue.done(&key, call.run_id, call.step_id, answered);
        match self.agents.execute_as(call, agent, cancel).await {
            Ok(answer) => {
                if !matches!(answer, Answer::Detached { .. } | Answer::Again { .. }) {
                    done(true).await?;
                }
                Ok(Queued::Answer(answer))
            }
            Err(AgentError::Limited { key: spent, limit }) => {
                if spent != key {
                    done(false).await?;
                }
                match self.queue.hit(Claim { key: &spent, ..claim }, &limit).await? {
                    Admission::Wait(pause) => wait(pause),
                    Admission::Refused(message) => refused(message),
                    Admission::Proceed => Err(AgentError::Limited { key: spent, limit }),
                }
            }
            // It goes on later, with its place in the queue.
            Err(AgentError::Cancelled) => Err(AgentError::Cancelled),
            Err(error) => {
                // No proof that the quota is back.
                done(false).await?;
                Err(error)
            }
        }
    }

    /// Read the output of an agent that worked on alone.
    pub async fn conclude(&self, call: &AgentCall<'_>, output: carrier_core::Object) -> Result<Answer, AgentError> {
        let key = quota_key(&self.agents.agent(call).await?);
        self.queue.done(&key, call.run_id, call.step_id, true).await?;
        self.agents.conclude(call, output).await
    }
}
