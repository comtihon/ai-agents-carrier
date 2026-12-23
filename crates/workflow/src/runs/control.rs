//! What people do to runs besides deciding: retry, restart, terminate, delete.

use std::sync::Arc;

use carrier_core::model::{Caller, Permission, Run, RunKind, RunStatus, StepStatus, WorkflowDefinition};
use carrier_core::ports::RunFilter;
use carrier_core::{Error, Result};
use carrier_graph::{Command, TokenStatus};

use super::document::{fail_step, is_open, show_ended, RunWriter};
use super::resume::require_control;
use super::{ensure_enabled, label, seed, unknown_run, RunService};

const TERMINATED: &str = "Terminated by user";

impl RunService {
    /// Continue a failed run at the step that failed; finished steps are kept.
    pub async fn retry(&self, caller: &Caller, run_id: &str) -> Result<Run> {
        require_control(caller)?;
        let run = self.get(caller, run_id).await?;
        let wrong_state = |status| Error::Conflict(format!("Run is not in failed state (status={})", label(status)));
        if run.status != RunStatus::Failed {
            return Err(wrong_state(run.status));
        }
        self.ensure_may_start(&run).await?;
        let workflow = self.definition_of(&run).await?;
        let workflow = workflow.ok_or_else(|| Error::Conflict("Workflow definition not available for retry".into()))?;
        let writer = self.take(&run, &[RunStatus::Failed], wrong_state).await?;
        let command = match self.retry_command(&run, &workflow).await {
            Ok(command) => command,
            Err(error) => {
                self.end_failed(&writer, &workflow, None, &error.to_string()).await?;
                return Err(error);
            }
        };
        let change = |run: &mut Run| {
            for status in run.step_statuses.values_mut().filter(|s| **s == StepStatus::Failed) {
                *status = StepStatus::Pending;
            }
            begin_again(run);
        };
        self.relaunch(&writer, workflow, command, change).await
    }

    async fn retry_command(&self, run: &Run, workflow: &WorkflowDefinition) -> Result<Command> {
        let checkpoints = &self.deps().checkpoints;
        let Some(checkpoint) = checkpoints.load(&run.id).await.map_err(Error::internal)? else {
            let state = seed::rebuilt_state(run, &workflow.steps);
            return Ok(match seed::position(run, &workflow.steps) {
                Some(step) => Command::Seed { node: step.id.clone(), state },
                None => Command::Start(state),
            });
        };
        let failed = checkpoint.tokens.iter().any(|t| matches!(t.status, TokenStatus::Failed { .. }));
        checkpoints.commit(&seed::rewind(checkpoint)).await.map_err(Error::internal)?;
        // Without a failed step the run was stopped from outside.
        Ok(if failed { Command::Retry } else { Command::Recover })
    }

    /// Run a finished or paused run again from `step_id`, forgetting what that
    /// step and the ones after it in the definition produced.
    pub async fn restart_from(&self, caller: &Caller, run_id: &str, step_id: &str) -> Result<Run> {
        require_control(caller)?;
        let run = self.get(caller, run_id).await?;
        let wrong_state = |status| match status {
            RunStatus::Running => Error::Conflict("Cannot restart a currently running workflow".into()),
            status => Error::Conflict(format!("Cannot restart a {} run", label(status))),
        };
        if matches!(run.status, RunStatus::Cancelled | RunStatus::Rejected | RunStatus::Running) {
            return Err(wrong_state(run.status));
        }
        self.ensure_may_start(&run).await?;
        let workflow = self.definition_of(&run).await?;
        let workflow = workflow.ok_or_else(|| Error::Conflict("Workflow definition unavailable".into()))?;
        let index = workflow.steps.iter().position(|s| s.id == step_id);
        let index = index.ok_or_else(|| Error::Conflict(format!("Unknown step_id: {step_id}")))?;
        // The state the step last started from; for one that never ran, what
        // the steps before it produced.
        let entry = self.deps().checkpoints.load_entry(run_id, step_id).await.map_err(Error::internal)?;
        let mut state = entry.unwrap_or_else(|| seed::rebuilt_state(&run, &workflow.steps[..index]));
        seed::drop_per_attempt(&mut state);

        let writer = self.take(&run, &[run.status], wrong_state).await?;
        self.stop_agents(run_id).await;
        self.close_children(run_id, "Parent run was restarted").await;
        self.0.mailbox.clear(run_id).await?;
        let again: Vec<String> = workflow.steps[index..].iter().map(|s| s.id.clone()).collect();
        let change = |run: &mut Run| {
            for step in again {
                run.step_inputs.remove(&step);
                run.step_outputs.remove(&step);
                run.dynamic.remove(&step);
                run.step_statuses.insert(step, StepStatus::Pending);
            }
            seed::drop_per_attempt(&mut run.state);
            begin_again(run);
        };
        self.relaunch(&writer, workflow, Command::Seed { node: step_id.to_owned(), state }, change).await
    }

    /// Stop a run and mark it failed; it can be retried.
    pub async fn terminate(&self, caller: &Caller, run_id: &str) -> Result<Run> {
        require_control(caller)?;
        let run = self.get(caller, run_id).await?;
        let inactive = |status| Error::Conflict(format!("Run is not active (status: {})", label(status)));
        if !matches!(run.status, RunStatus::Running | RunStatus::WaitingAgent | RunStatus::WaitingQuota) {
            return Err(inactive(run.status));
        }
        // Taking the run fences its executor out, here or elsewhere, so it
        // cannot write the run back to `running`.
        let Some(run) = self.claim(run_id, true).await? else {
            return Err(self.status_of(run_id).await?.map_or_else(unknown_run, inactive));
        };
        self.abandon_local(run_id);
        self.close_children(run_id, "Parent run was terminated").await;
        let writer = RunWriter::new(Arc::clone(&self.deps().runs), &run);
        let stop = |run: &mut Run| {
            let open = run.step_statuses.iter().filter(|(_, status)| is_open(**status));
            let open: Vec<String> = open.map(|(step, _)| step.clone()).collect();
            for step in open {
                fail_step(run, &step, TERMINATED);
            }
            show_ended(run, RunStatus::Failed, Some(TERMINATED));
        };
        writer.edit(stop).await?;
        match self.definition_of(&run).await {
            Ok(Some(workflow)) => self.finalise(&writer, &workflow, None).await?,
            Ok(None) | Err(_) => {
                tracing::warn!(run = run_id, "no definition to run on_finish with");
                self.stop_agents(run_id).await;
                self.release(&writer, false).await;
            }
        }
        self.deps().runs.get(run_id).await?.ok_or_else(unknown_run)
    }

    /// Delete a run and everything stored for it, stopping it first.
    pub async fn delete(&self, caller: &Caller, run_id: &str) -> Result<()> {
        caller.require(Permission::Delete)?;
        let run = self.get(caller, run_id).await?;
        if !run.status.is_terminal() {
            self.claim(run_id, true).await?;
            self.abandon_local(run_id);
            self.close_children(run_id, "Parent run was deleted").await;
        }
        self.stop_agents(run_id).await;
        for listener in &self.deps().listeners {
            if let Err(error) = listener.deleted(&run).await {
                tracing::warn!(run = run_id, %error, "cleaning up after a deleted run failed");
            }
        }
        if let Err(error) = self.erase(run_id).await {
            tracing::warn!(run = run_id, %error, "could not delete what the run stored");
        }
        self.deps().runs.delete(run_id).await.map(drop)
    }

    // ── shared ──────────────────────────────────────────────────────────

    async fn status_of(&self, run_id: &str) -> Result<Option<RunStatus>> {
        Ok(self.deps().runs.get(run_id).await?.map(|run| run.status))
    }

    /// Replaying steps starts the workflow again, so a disabled one refuses.
    /// Judged by the stored definition, not by the run's snapshot.
    async fn ensure_may_start(&self, run: &Run) -> Result<()> {
        match self.deps().workflows.get(&run.graph_id).await? {
            Some(workflow) => ensure_enabled(&workflow),
            None => Ok(()),
        }
    }

    /// Move the run to `running` and own it. Of several concurrent requests
    /// one succeeds.
    async fn take(&self, run: &Run, from: &[RunStatus], refused: impl Fn(RunStatus) -> Error) -> Result<RunWriter> {
        let runs = &self.deps().runs;
        if runs.transition(&run.id, from, RunStatus::Running).await?.is_none() {
            return Err(self.status_of(&run.id).await?.map_or_else(unknown_run, refused));
        }
        let claimed = self.claim(&run.id, true).await?.ok_or_else(unknown_run)?;
        Ok(RunWriter::new(Arc::clone(runs), &claimed))
    }

    async fn relaunch(
        &self,
        writer: &RunWriter,
        workflow: WorkflowDefinition,
        command: Command,
        change: impl FnOnce(&mut Run) + Send,
    ) -> Result<Run> {
        let run = writer.edit(change).await?;
        self.launch(run.clone(), workflow, command);
        Ok(run)
    }

    /// Drop the execution of a run that was claimed over its head.
    pub(super) fn abandon_local(&self, run_id: &str) {
        if let Some(active) = self.active().remove(run_id) {
            active.lost.cancel();
        }
    }

    /// End the unfinished job runs of a run whose dynamic step is gone.
    pub(super) async fn close_children(&self, run_id: &str, reason: &str) {
        let filter = RunFilter {
            parent_run_id: Some(run_id.to_owned()),
            include_jobs: true,
            statuses: RunStatus::INCOMPLETE.to_vec(),
            limit: 500,
            ..RunFilter::default()
        };
        let children = match self.deps().runs.list(&filter).await {
            Ok((children, _)) => children,
            Err(error) => {
                tracing::warn!(run = run_id, %error, "could not look for the run's jobs");
                return;
            }
        };
        for child in children.into_iter().filter(|c| c.kind == RunKind::Job) {
            if let Err(error) = self.close_job(&child.id, reason).await {
                tracing::warn!(run = run_id, job = %child.id, %error, "could not stop a job of the run");
            }
        }
    }

    pub(super) async fn close_job(&self, job_id: &str, reason: &str) -> Result<()> {
        self.stop_agents(job_id).await;
        let Some(claimed) = self.claim(job_id, true).await? else { return Ok(()) };
        let writer = RunWriter::new(Arc::clone(&self.deps().runs), &claimed);
        writer.edit(|run| show_ended(run, RunStatus::Cancelled, Some(reason))).await?;
        self.release(&writer, false).await;
        Ok(())
    }
}

fn begin_again(run: &mut Run) {
    run.current_step = None;
    run.agent_url = None;
    run.pause = None;
    run.waiting_transition = None;
    run.recovery_attempts = 0;
    run.state.shift_remove("error");
}
