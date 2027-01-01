//! Agents that speak the HTTP protocol: given their task once, then polled.
//! Between two looks nothing is held here but the task's record.

use carrier_core::ports::{AgentOutput, Launched, Usage};
use carrier_core::{json, live, Object, Result, Value};

use super::HostedRuntime;
use crate::concurrency::Slot;
use crate::model::{edit, AgentTaskRecord, TaskStatus};
use crate::runtimes::http::{final_output, AgentState};
use crate::runtimes::{Assignment, Desk, Place, Server};
use crate::tokens::Tokens;

/// The final output, if there is one. What it says about tokens is shown at
/// once, so that it is known even when the attempt counts as failed.
async fn delivered(job: &Assignment, outputs: &[Value]) -> Option<Object> {
    let output = final_output(outputs)?;
    if let Some(used) = Tokens::of_output(&output) {
        job.notes.show(live::LIVE_TOKEN_USAGE, true, used.plain()).await;
    }
    Some(output)
}

impl HostedRuntime {
    /// Do what can be done for the task now. `whole`: `job` has everything an
    /// agent is given; without it `None` says that this is needed.
    pub(super) async fn advance(&self, job: &Assignment, whole: bool) -> Result<Option<Launched>> {
        let mut slot = self.desk.slot(job, None).await?;
        let result = self.next(job, &mut slot, whole).await;
        job.notes.flush().await;
        match &result {
            // The slot, or the place in its queue, stays with the task.
            Ok(None | Some(Launched::Again { .. })) => return result,
            Ok(Some(_)) => {}
            Err(_) => {
                let server = self.take_server(job, TaskStatus::Failed).await?;
                self.host.stop(Place { server: server.as_deref(), ..job.place() }).await;
                self.desk.waited(job).await?;
            }
        }
        slot.release().await;
        result
    }

    fn poll_again(&self) -> Option<Launched> {
        Some(Launched::Again { after: self.polling.interval.min(self.desk.slots.timing().longest_look()) })
    }

    async fn next(&self, job: &Assignment, slot: &mut Slot, whole: bool) -> Result<Option<Launched>> {
        let record = self.desk.record(job).await?;
        // It may push its output, even while nobody looks.
        match (record.status, delivered(job, &record.outputs).await) {
            (TaskStatus::Finished, output) => return self.finish(job, output.unwrap_or_default()).await.map(Some),
            (TaskStatus::Failed, Some(output)) => {
                let error = output.get("error").map(carrier_expr::python_str).unwrap_or_default();
                return Err(job.error(format!("Agent error: {error}")));
            }
            _ => {}
        }
        if let Some(agent_url) = &record.agent_url {
            // A server that did not outlive carrier is replaced.
            if !job.options.recovered || self.http.is_healthy(agent_url).await {
                slot.retake().await?;
                return self.poll(job, &record, agent_url, whole).await;
            }
            if whole {
                self.desk.update(job, |record| (record.agent_url, record.handed_over) = (None, false)).await?;
            }
        }
        if let Some(after) = self.desk.admit(job, slot).await? {
            return Ok(Some(Launched::Again { after }));
        }
        if !whole {
            return Ok(None);
        }
        self.desk.announce(job).await?;
        let agent_url = self.place(job).await?;
        self.desk
            .update(job, |record| {
                record.agent_url = Some(agent_url.clone());
                record.unreachable = 0;
            })
            .await?;
        Ok(self.poll_again())
    }

    /// Have a server with the task given to it.
    async fn place(&self, job: &Assignment) -> Result<String> {
        let record = self.desk.record(job).await?;
        // An execution that was cut off may have got this far.
        let place = Place { server: record.server.as_deref(), ..job.place() };
        let server = match self.host.running(place).await {
            Some(server) => server,
            None => self.start_server(job, Self::host_task(job, place)).await?,
        };
        self.desk.update(job, |record| record.server = Some(server.name.clone())).await?;
        if record.handed_over && self.has_task(job, &server.url).await? {
            return Ok(server.url);
        }
        // First, so that it is never given twice without a look at it.
        self.desk.update(job, |record| record.handed_over = true).await?;
        if self.first_hand_over(job, &server).await? || record.handed_over {
            return Ok(server.url);
        }
        // It worked for an earlier step of this run, and would answer with the
        // output of that.
        self.host.stop(Place { server: Some(&server.name), ..job.place() }).await;
        let server = self.start_server(job, Self::host_task(job, job.place())).await?;
        self.desk.update(job, |record| record.server = Some(server.name.clone())).await?;
        if self.first_hand_over(job, &server).await? {
            return Ok(server.url);
        }
        Err(job.error(format!("the new agent at {} refuses its task", server.url)))
    }

    async fn first_hand_over(&self, job: &Assignment, server: &Server) -> Result<bool> {
        let place = Place { server: Some(&server.name), ..job.place() };
        let given = self.hand_over(job, place, &server.url).await;
        given.map_err(|error| job.error(format!("Failed to start agent at {}: {error}", server.url)))
    }

    /// Whether an agent that may have been given the task did get it.
    async fn has_task(&self, job: &Assignment, agent_url: &str) -> Result<bool> {
        let Ok(poll) = self.http.poll(agent_url).await else { return Ok(false) };
        if !poll.outputs.is_empty() {
            self.desk.update(job, |record| record.outputs.extend(poll.outputs.iter().cloned())).await?;
        }
        // Without an output, "finished" is about an earlier step's task.
        Ok(poll.status == AgentState::Working || final_output(&poll.outputs).is_some())
    }

    async fn hand_over(&self, job: &Assignment, place: Place<'_>, agent_url: &str) -> Result<bool> {
        let callback = self.host.callback_url();
        let binding = self.host.binding(place);
        let mut config = self.desk.issue(job, binding.clone(), &callback).await?.config;
        // Its `/runs/{id}/agent/*` calls carry this.
        match self.desk.grants.callback(&Desk::scope(job, binding)).await {
            Ok(Some(token)) => drop(config.insert("callback_grant".into(), token.into())),
            Ok(None) => {}
            Err(error) => tracing::error!(task = place.task_id, %error, "could not mint the callback grant"),
        }
        let start = json!({
            "run_id": place.run_id,
            "task_id": place.task_id,
            "input": job.options.input,
            "callback_url": callback,
            "agent_config": config,
        });
        self.http.start(agent_url, &start).await
    }

    async fn poll(
        &self,
        job: &Assignment,
        record: &AgentTaskRecord,
        agent_url: &str,
        whole: bool,
    ) -> Result<Option<Launched>> {
        let poll = match self.http.poll(agent_url).await {
            Ok(poll) => poll,
            Err(error) => {
                let (failed, limit) = (record.unreachable + 1, self.polling.max_loops);
                tracing::warn!(task = record.id, failed, %error, "polling an agent failed");
                if failed >= limit {
                    return Err(job.error(format!("agent unreachable after {limit} poll attempts")));
                }
                self.desk.update(job, |record| record.unreachable = failed).await?;
                return Ok(self.poll_again());
            }
        };
        for line in poll.progress() {
            job.notes.add(line).await;
        }
        if !poll.outputs.is_empty() || record.unreachable > 0 {
            // Progress is delivered once; a final output maybe before the agent
            // says that it finished, and maybe again with every poll.
            self.desk
                .update(job, |record| {
                    record.unreachable = 0;
                    let new = poll.outputs.iter().filter(|o| o["type"] != "final" || record.outputs.last() != Some(o));
                    let new: Vec<_> = new.cloned().collect();
                    record.outputs.extend(new);
                })
                .await?;
        }
        match poll.status {
            AgentState::Finished => {
                let output = delivered(job, &self.desk.record(job).await?.outputs).await;
                if output.is_none() {
                    tracing::warn!(task = record.id, "an agent finished without a final output");
                }
                self.finish(job, output.unwrap_or_default()).await.map(Some)
            }
            AgentState::Failed => {
                let output = delivered(job, &self.desk.record(job).await?.outputs).await.unwrap_or_default();
                Err(job.error(match output.get("error").map(carrier_expr::python_str) {
                    Some(error) if !error.is_empty() => format!("Agent error: {error}"),
                    _ => "agent reported failure".into(),
                }))
            }
            AgentState::Idle if !whole => Ok(None),
            AgentState::Idle => self.recover(job, agent_url).await,
            AgentState::Working | AgentState::Unknown => Ok(self.poll_again()),
        }
    }

    /// The agent lost its task: take what it delivered if that completes the
    /// task, else give it the task again.
    async fn recover(&self, job: &Assignment, agent_url: &str) -> Result<Option<Launched>> {
        let record = self.desk.record(job).await?;
        if job.options.use_meta_llm && self.desk.judge.is_complete(&job.options.input, &record.outputs).await {
            return self.finish(job, final_output(&record.outputs).unwrap_or_default()).await.map(Some);
        }
        let (attempt, limit) = (record.loop_count + 1, self.polling.max_loops);
        if attempt >= limit {
            return Err(job.error(format!("agent idle after {limit} recovery attempts")));
        }
        self.desk.update(job, |record| record.loop_count = attempt).await?;
        tracing::info!(task = record.id, attempt, "giving an idle agent its task again");
        let place = Place { server: record.server.as_deref(), ..job.place() };
        if let Err(error) = self.hand_over(job, place, agent_url).await {
            tracing::warn!(task = record.id, %error, "could not give an agent its task again");
        }
        Ok(self.poll_again())
    }

    /// End the attempt; the server it had, for the one caller that gets it.
    async fn take_server(&self, job: &Assignment, status: TaskStatus) -> Result<Option<String>> {
        let mut server = None;
        edit(&*self.desk.tasks, &job.options.task_id, |record| {
            record.status = status;
            server = record.server.take();
            true
        })
        .await?;
        Ok(server)
    }

    async fn finish(&self, job: &Assignment, fields: Object) -> Result<Launched> {
        let agent_url = self.desk.record(job).await?.agent_url.unwrap_or_default();
        if let Some(server) = self.take_server(job, TaskStatus::Finished).await? {
            self.host.finished(Place { server: Some(&server), ..job.place() }, &agent_url).await;
        }
        let text = fields.get("result").map(carrier_expr::python_str).unwrap_or_default();
        Ok(Launched::Finished(AgentOutput { text, fields, usage: Usage::default(), workspace: None }))
    }
}
