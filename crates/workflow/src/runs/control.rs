//! What people do to runs besides deciding: retry, restart, terminate, delete.

use std::sync::Arc;

use carrier_core::model::{Caller, Permission, Run, RunStatus, StepStatus, WorkflowDefinition};
use carrier_core::{Error, Object, Result};
use carrier_graph::{Checkpoint, Command};

use super::admission::Turn;
use super::document::{fail_step, failures, is_open, merged_state, show_ended, show_passed, RunWriter, TERMINATED};
use super::resume::require_control;
use super::{ensure_enabled, label, seed, unknown_run, RunService};
use crate::on_finish::SUBJECT_GONE;

impl RunService {
    /// Continue a failed run at the step that failed; finished steps are kept.
    /// One that came to its end past a failure runs only the failed steps again.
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
        let graph = self.deps().compiler.compile(&workflow).ok();
        let writer = self.take(&run, &[RunStatus::Failed], wrong_state).await?;
        let checkpoints = &self.deps().checkpoints;
        let mut stood = None;
        let prepared = async {
            // An answer to a question that is going to be asked again.
            self.0.mailbox.clear(run_id).await?;
            let stored = checkpoints.load(run_id).await.map_err(Error::internal)?;
            let Some(mut checkpoint) = stored.or(seed::checkpoint(&run, &workflow.steps, graph.as_ref())) else {
                return Ok(Command::Start(seed::rebuilt_state(&run, &workflow.steps)));
            };
            if checkpoint.tokens.is_empty() {
                let mut ended = run.clone();
                show_passed(&mut ended, &checkpoint);
                failures(&ended).iter().for_each(|(step, _)| checkpoint.run_again(step));
            }
            checkpoints.commit(&seed::rewind(checkpoint.clone())).await.map_err(Error::internal)?;
            stood = Some(checkpoint);
            Ok(Command::Recover)
        };
        let command = match prepared.await {
            Ok(command) => command,
            Err(error) => {
                self.end_failed(&writer, &workflow, None, &Error::to_string(&error)).await?;
                return Err(error);
            }
        };
        let change = |run: &mut Run| {
            show_retried(run, stood.as_ref());
            begin_again(run);
        };
        self.relaunch(&writer, workflow, command, change).await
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
        let mut shown = merged_state(&state, &run.state);
        seed::drop_per_attempt(&mut shown);
        let change = |run: &mut Run| {
            for step in &again {
                run.step_inputs.remove(step);
                run.step_outputs.remove(step);
                run.dynamic.remove(step);
                run.step_statuses.insert(step.clone(), StepStatus::Pending);
            }
            run.state = shown;
            begin_again(run);
        };
        // Stored before the caller learns that the run starts again: whoever
        // takes the run over from here on goes on at that step.
        if let Err(error) = self.move_to(&run, &again, state).await {
            self.release(&writer, true).await;
            return Err(error);
        }
        self.relaunch(&writer, workflow, Command::Recover, change).await
    }

    /// Go on at the first of the steps `again`, as if none of them had run. The
    /// steps before it that failed stay failed.
    async fn move_to(&self, run: &Run, again: &[String], state: Object) -> Result<()> {
        let step_id = &again[0];
        let checkpoints = &self.deps().checkpoints;
        let stored = checkpoints.load(&run.id).await.map_err(Error::internal)?;
        let mut moved = match &stored {
            Some(stored) => stored.moved_to(step_id, state),
            None => Checkpoint::at(&*run.id, Some(step_id), state),
        };
        for (step, error) in failures(run).into_iter().filter(|(step, _)| !again.iter().any(|one| one == step)) {
            moved.leave_behind(step, error, stored.as_ref(), again);
        }
        moved.seq += 1;
        checkpoints.commit(&moved).await.map_err(Error::internal)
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
                self.end_turn(&run).await;
                self.release(&writer, false).await;
            }
        }
        self.deps().runs.get(run_id).await?.ok_or_else(unknown_run)
    }

    /// Cancel a run that waits for a person's decision. `false` when somebody
    /// decided, or anything else happened to it, meanwhile.
    pub(super) async fn cancel_waiting(&self, run_id: &str, reason: &str) -> Result<bool> {
        let waits = |run: &Run| run.status == RunStatus::WaitingApproval;
        if !self.deps().runs.get(run_id).await?.as_ref().is_some_and(waits) {
            return Ok(false);
        }
        // Not by force: whoever holds it is about to go on with it.
        let Some(run) = self.claim(run_id, false).await? else { return Ok(false) };
        let writer = RunWriter::new(Arc::clone(&self.deps().runs), &run);
        if !waits(&run) || !self.0.mailbox.all(run_id).await?.is_empty() {
            self.release(&writer, true).await;
            return Ok(false);
        }
        self.close_children(run_id, reason).await;
        let cancel = |run: &mut Run| {
            let open: Vec<String> =
                run.step_statuses.iter().filter(|(_, s)| is_open(**s)).map(|(step, _)| step.clone()).collect();
            for step in open {
                run.step_statuses.insert(step, StepStatus::Skipped);
            }
            show_ended(run, RunStatus::Cancelled, Some(reason));
            run.state.insert(SUBJECT_GONE.into(), true.into());
        };
        writer.edit(cancel).await?;
        match self.definition_of(&run).await? {
            Some(workflow) => self.finalise(&writer, &workflow, None).await?,
            None => self.release(&writer, false).await,
        }
        Ok(true)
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
        self.end_turn(&run).await;
        self.dispose(&run).await;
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
        self.launch(run.clone(), workflow, command, Turn::now());
        Ok(run)
    }

    /// Drop the execution of a run that was claimed over its head.
    pub(super) fn abandon_local(&self, run_id: &str) {
        if let Some(active) = self.active().remove(run_id) {
            active.lost.cancel();
        }
    }
}

/// The statuses of a failed run that goes on from `stood`. A step that no
/// branch stands at is not run again, however it ended.
fn show_retried(run: &mut Run, stood: Option<&Checkpoint>) {
    if let Some(checkpoint) = stood {
        show_passed(run, checkpoint);
    }
    let again = |step: &str| stood.is_none_or(|checkpoint| checkpoint.tokens.iter().any(|token| token.node == step));
    for (step, status) in run.step_statuses.iter_mut().filter(|(_, status)| **status == StepStatus::Failed) {
        if again(step) {
            *status = StepStatus::Pending;
        }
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
