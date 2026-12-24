//! Executing one run: from claiming it to its end or next pause.

use std::collections::HashSet;
use std::sync::Arc;

use carrier_core::interrupt::Waiting;
use carrier_core::model::{Run, RunStatus, StepStatus, WorkflowDefinition};
use carrier_core::{Error, Result, Value};
use carrier_expr::truthy;
use carrier_graph::{control, Command, Engine, EngineError, Inbox, Progress, ResumeError, RunHandle, StoreError};
use futures::stream::{FuturesUnordered, StreamExt};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::document::{self, fail_step, show_ended, show_paused, Projection, RunWriter};
use super::{Active, RunService};
use crate::compile::{StateReducer, REJECTED};
use crate::on_finish;

/// How an execution ended.
enum End {
    Progress(Progress),
    /// Another replica owns the run.
    Lost,
    /// Storage failed; a peer, or this process, takes the run up again.
    Interrupted(EngineError),
}

impl RunService {
    /// Execute a claimed run in the background.
    pub(super) fn launch(&self, run: Run, workflow: WorkflowDefinition, command: Command) {
        let (handle, inbox) = control();
        let active = Active { handle, epoch: run.epoch, lost: CancellationToken::new() };
        if let Some(previous) = self.active().insert(run.id.clone(), active.clone()) {
            previous.lost.cancel();
        }
        if self.0.closing.is_cancelled() {
            active.handle.stop();
        }
        let service = self.clone();
        self.0.tasks.spawn(async move {
            let writer = RunWriter::new(Arc::clone(&service.deps().runs), &run);
            let result = service.execute(&writer, &workflow, command, &active, inbox).await;
            service.forget(&writer);
            let settled = match result {
                Ok(end) => service.settle(&writer, &workflow, end).await,
                Err(error) => service.end_failed(&writer, &workflow, None, &error.to_string()).await,
            };
            if let Err(error) = settled {
                // The document still says `running`: the run is taken up again.
                tracing::error!(run = %run.id, %error, "could not record how the run went");
                service.release(&writer, true).await;
            }
        });
    }

    /// The execution is over; a later one of the same run is left alone.
    fn forget(&self, writer: &RunWriter) {
        let mut active = self.active();
        if active.get(&writer.run_id).is_some_and(|a| a.epoch == writer.epoch) {
            active.remove(&writer.run_id);
            self.deps().compiler.tracer().forget(&writer.run_id);
        }
    }

    async fn execute(
        &self,
        writer: &RunWriter,
        workflow: &WorkflowDefinition,
        command: Command,
        active: &Active,
        mut inbox: Inbox,
    ) -> Result<End> {
        let graph = Arc::new(self.deps().compiler.compile(workflow)?);
        let projection = Projection::new(
            writer.clone(),
            &workflow.steps,
            self.0.mailbox.clone(),
            self.deps().compiler.tracer().clone(),
        );
        let engine = Engine::new(graph, Arc::clone(&self.deps().checkpoints))
            .with_observer(Arc::new(projection))
            .with_reducer(Arc::new(StateReducer));
        let mut command = command;
        let mut handle = active.handle.clone();
        loop {
            let resumed = match &command {
                Command::Resume { node, .. } => Some(node.clone()),
                _ => None,
            };
            let result = tokio::select! {
                biased;
                () = active.lost.cancelled() => return Ok(End::Lost),
                () = self.keep(writer, &handle, resumed.clone()) => return Ok(End::Lost),
                result = engine.execute(&writer.run_id, command, inbox) => result,
            };
            return Ok(match (result, resumed) {
                (Ok(progress), _) => End::Progress(progress),
                (Err(EngineError::NotWaiting { .. }), Some(step)) => {
                    // The step was answered or left meanwhile: an outdated value.
                    self.0.mailbox.remove(&writer.run_id, &step).await?;
                    command = Command::Recover;
                    (handle, inbox) = control();
                    if let Some(current) = self.active().get_mut(&writer.run_id).filter(|a| a.epoch == writer.epoch) {
                        current.handle = handle.clone();
                    }
                    if self.0.closing.is_cancelled() {
                        handle.stop();
                    }
                    continue;
                }
                (Err(EngineError::Store(StoreError::Stale { .. })), _) => End::Lost,
                (Err(error @ (EngineError::Store(_) | EngineError::Observer(_))), _) => End::Interrupted(error),
                (Err(error), _) => return Err(Error::Invalid(error.to_string())),
            });
        }
    }

    /// Hold the lease and hand over values other replicas left. Returns only
    /// when the lease is lost. `taken` is the step whose value the execution
    /// begins with.
    async fn keep(&self, writer: &RunWriter, handle: &RunHandle, taken: Option<String>) {
        let config = &self.0.config;
        let mut held_until = Instant::now() + config.lease_ttl;
        let mut deliveries = FuturesUnordered::new();
        let mut taken: HashSet<String> = taken.into_iter().collect();
        loop {
            match self.0.mailbox.all(&writer.run_id).await {
                Ok(mail) => {
                    for (step, value) in mail {
                        if taken.insert(step.clone()) {
                            deliveries.push(self.deliver_mail(&writer.run_id, step, value, handle));
                        }
                    }
                }
                Err(error) => {
                    tracing::warn!(run = %writer.run_id, %error, "could not look for values left for the run")
                }
            }
            let next_beat = tokio::time::sleep(config.heartbeat);
            tokio::pin!(next_beat);
            loop {
                tokio::select! {
                    () = &mut next_beat => break,
                    Some(step) = deliveries.next() => taken.remove(&step),
                };
            }
            if deliveries.is_empty() {
                taken.clear();
            }
            let renewed =
                self.deps().runs.renew(&writer.run_id, &config.instance_id, writer.epoch, config.lease_ttl).await;
            match renewed {
                Ok(true) => held_until = Instant::now() + config.lease_ttl,
                Ok(false) => {
                    tracing::warn!(run = %writer.run_id, "lost the run to another execution");
                    return;
                }
                Err(error) => {
                    tracing::warn!(run = %writer.run_id, %error, "could not renew the lease");
                    if Instant::now() >= held_until {
                        return;
                    }
                }
            }
        }
    }

    /// Returns `step` once its value is committed or dropped. A value for a
    /// step that still runs is held by the engine until the step waits for it.
    async fn deliver_mail(&self, run_id: &str, step: String, value: Value, handle: &RunHandle) -> String {
        // Committing the value removes it from the mailbox.
        if handle.resume(step.clone(), value).await == Err(ResumeError::NotWaiting) {
            tracing::warn!(run = %run_id, %step, "dropped a value for a step that does not wait for it");
            if let Err(error) = self.0.mailbox.remove(run_id, &step).await {
                tracing::warn!(run = %run_id, %step, %error, "could not drop an outdated value");
            }
        }
        step
    }

    async fn settle(&self, writer: &RunWriter, workflow: &WorkflowDefinition, end: End) -> Result<()> {
        let progress = match end {
            End::Progress(progress) => progress,
            End::Lost => return Ok(()),
            End::Interrupted(error) => {
                tracing::error!(run = %writer.run_id, %error, "execution was interrupted");
                self.release(writer, true).await;
                return Ok(());
            }
        };
        match progress {
            Progress::Completed(state) => {
                let rejected = state.get(REJECTED).is_some_and(truthy);
                let status = if rejected { RunStatus::Rejected } else { RunStatus::Completed };
                writer.edit(|run| show_ended(run, status, None)).await?;
                self.finalise(writer, workflow, None).await
            }
            Progress::Failed { failure, .. } => {
                self.end_failed(writer, workflow, Some(&failure.node), &failure.error).await
            }
            Progress::Cancelled { reason, .. } => {
                let cancel = |run: &mut Run| {
                    show_ended(run, RunStatus::Cancelled, Some(&reason));
                    run.state.insert(on_finish::SUBJECT_GONE.into(), true.into());
                };
                writer.edit(cancel).await?;
                self.finalise(writer, workflow, None).await
            }
            Progress::Paused { waiting, .. } => {
                let parse = |s: carrier_graph::Suspended| Ok((s.node, Waiting::from_interrupt(&s.interrupt)?));
                let waiting = waiting.into_iter().map(parse).collect::<Result<Vec<_>>>()?;
                writer.edit(|run| show_paused(run, &waiting)).await?;
                self.release(writer, false).await;
                // A value posted while the run still looked busy.
                if !self.0.mailbox.all(&writer.run_id).await?.is_empty() {
                    self.wake(&writer.run_id).await?;
                }
                Ok(())
            }
            Progress::Stopped => {
                writer.edit(|run| run.recovery_attempts = 0).await?;
                self.release(writer, true).await;
                Ok(())
            }
        }
    }

    /// End the run as failed, at `step` if one is to blame.
    pub(super) async fn end_failed(
        &self,
        writer: &RunWriter,
        workflow: &WorkflowDefinition,
        step: Option<&str>,
        error: &str,
    ) -> Result<()> {
        let fail = |run: &mut Run| {
            if let Some(step) = step {
                fail_step(run, step, error);
                run.current_step = Some(step.to_owned());
            }
            for status in run.step_statuses.values_mut().filter(|s| document::is_open(**s)) {
                *status = StepStatus::Pending;
            }
            show_ended(run, RunStatus::Failed, Some(error));
        };
        writer.edit(fail).await?;
        self.finalise(writer, workflow, step).await
    }

    /// Everything that follows a final status, which is already stored. Only a
    /// storage failure of the `on_finish` marker is an error.
    pub(super) async fn finalise(
        &self,
        writer: &RunWriter,
        workflow: &WorkflowDefinition,
        failed_step: Option<&str>,
    ) -> Result<()> {
        let run_id = &writer.run_id;
        let run = self.run_on_finish(writer, workflow, failed_step).await?;
        self.close_children(run_id, "Parent run is no longer active").await;
        self.stop_agents(run_id).await;
        self.tell_ended(&run).await;
        if let Err(error) = self.0.mailbox.clear(run_id).await {
            tracing::warn!(run = %run_id, %error, "could not clear values left for the run");
        }
        self.release(writer, false).await;
        if let Some(keep) = workflow.keep_runs {
            self.prune(&workflow.id, keep).await;
        }
        Ok(())
    }

    async fn run_on_finish(
        &self,
        writer: &RunWriter,
        workflow: &WorkflowDefinition,
        failed_step: Option<&str>,
    ) -> Result<Run> {
        let run = self.deps().runs.get(&writer.run_id).await?.ok_or_else(super::unknown_run)?;
        if workflow.on_finish.is_empty() || run.state.contains_key(on_finish::RECORD) {
            return Ok(run);
        }
        let steps = match on_finish::build(&self.deps().compiler, workflow) {
            Ok(steps) => steps,
            Err(error) => {
                tracing::error!(run = %run.id, %error, "on_finish cannot run");
                return Ok(run);
            }
        };
        let record = on_finish::begin(&run);
        let marker = record.clone();
        writer.edit(|run| drop(run.state.insert(on_finish::RECORD.into(), marker))).await?;
        let state = on_finish::finish_state(&run, failed_step);
        let record = on_finish::execute(&run, steps, state, record).await;
        let record = |run: &mut Run| {
            run.state.insert(on_finish::RECORD.into(), record);
            self.deps().compiler.tracer().store(&run.id, &mut run.trace_data, &[]);
        };
        writer.edit(record).await
    }

    pub(super) async fn stop_agents(&self, run_id: &str) {
        for runtime in &self.deps().runtimes {
            if let Err(error) = runtime.cleanup(run_id).await {
                tracing::warn!(run = %run_id, runtime = ?runtime.kind(), %error, "could not stop the run's agents");
            }
        }
    }

    pub(super) async fn release(&self, writer: &RunWriter, hand_over: bool) {
        let RunWriter { store, run_id, epoch } = writer;
        if let Err(error) = store.release(run_id, &self.0.config.instance_id, *epoch, hand_over).await {
            // The lease runs out by itself.
            tracing::warn!(run = %run_id, %error, "could not release the run");
        }
    }

    async fn prune(&self, workflow_id: &str, keep: u32) {
        let pruned = match self.deps().runs.prune(workflow_id, keep).await {
            Ok(pruned) => pruned,
            Err(error) => {
                tracing::warn!(workflow = workflow_id, %error, "could not prune old runs");
                return;
            }
        };
        for run_id in pruned {
            if let Err(error) = self.erase(&run_id).await {
                tracing::warn!(run = %run_id, %error, "could not delete what a pruned run stored");
            }
        }
    }

    /// Delete everything stored for a run except its document.
    pub(super) async fn erase(&self, run_id: &str) -> Result<()> {
        self.deps().checkpoints.delete(run_id).await.map_err(Error::internal)?;
        self.0.mailbox.clear(run_id).await?;
        match &self.deps().outputs {
            Some(outputs) => outputs.delete_run(run_id).await,
            None => Ok(()),
        }
    }
}
