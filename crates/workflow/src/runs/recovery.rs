//! Runs whose executor is gone, and leaving without losing any.

use std::sync::Arc;
use std::time::Duration;

use carrier_core::live::is_live;
use carrier_core::model::{Run, RunStatus, StepStatus, WorkflowDefinition};
use carrier_core::{Error, Result};
use carrier_graph::{Checkpoint, Command};
use chrono::Utc;
use futures::future::join_all;

use super::admission::Turn;
use super::document::{show_ended, RunWriter};
use super::{seed, RunService};
use crate::definition::change_stored;
use crate::jitter;

/// Most runs looked at in one sweep.
const BATCH: u32 = 100;

impl RunService {
    /// Take runs of dead replicas over until [`Self::shutdown`]. Also picks up
    /// what this replica's previous process left behind.
    pub async fn watch_abandoned(&self) {
        while !self.0.closing.is_cancelled() {
            if let Err(error) = self.take_over_abandoned().await {
                tracing::error!(%error, "looking for abandoned runs failed");
            }
            tokio::select! {
                () = self.0.closing.cancelled() => return,
                () = tokio::time::sleep(jitter(self.0.config.takeover_interval)) => {}
            }
        }
    }

    /// One pass; the ids of the runs taken over.
    pub async fn take_over_abandoned(&self) -> Result<Vec<String>> {
        let mut taken = Vec::new();
        for run in self.deps().runs.abandoned(Utc::now(), BATCH).await? {
            if self.local(&run.id).is_some() {
                continue;
            }
            match self.take_over(&run).await {
                Ok(true) => taken.push(run.id),
                Ok(false) => {}
                Err(error) => tracing::error!(run = %run.id, %error, "could not take the run over"),
            }
        }
        Ok(taken)
    }

    async fn take_over(&self, candidate: &Run) -> Result<bool> {
        if candidate.status != RunStatus::Running {
            // It had paused, but its executor died before letting go of it.
            let Some(run) = self.claim(&candidate.id, false).await? else { return Ok(false) };
            self.leave_paused(&RunWriter::new(Arc::clone(&self.deps().runs), &run)).await?;
            return Ok(true);
        }
        let max = self.0.config.max_recoveries;
        if max > 0 && candidate.recovery_attempts >= max {
            self.quarantine(candidate).await?;
            return Ok(false);
        }
        // `None`: a peer was faster, or the run moved on.
        let Some(run) = self.claim(&candidate.id, false).await? else { return Ok(false) };
        let attempt = self.deps().runs.count_recovery(&run.id).await?;
        tracing::warn!(run = %run.id, workflow = %run.graph_id, attempt, "taking an abandoned run over");
        self.close_orphans(&run, "Parent run taken over by another replica, which has no use for this job").await;
        let writer = RunWriter::new(Arc::clone(&self.deps().runs), &run);
        let Some(workflow) = self.definition_of(&run).await? else {
            let error = "Workflow definition not available after a server restart";
            writer.edit(|run| show_ended(run, RunStatus::Failed, Some(error))).await?;
            self.end_turn(&run).await;
            self.release(&writer, false).await;
            return Ok(false);
        };
        let checkpoint = self.deps().checkpoints.load(&run.id).await.map_err(Error::internal)?;
        let turn = Turn::of_abandoned(&run, checkpoint.as_ref());
        let started = run.step_statuses.values().any(|s| *s != StepStatus::Pending);
        let command = if let Some(checkpoint) = checkpoint {
            self.drop_taken_mail(&checkpoint).await?;
            Command::Recover
        } else if !started {
            // Not what was noted while the run waited for its turn.
            let state = run.state.iter().filter(|(key, _)| !is_live(key));
            Command::Start(state.map(|(key, value)| (key.clone(), value.clone())).collect())
        } else {
            // One that does not compile is reported when the run is launched.
            let graph = self.deps().compiler.compile(&workflow).ok();
            match seed::checkpoint(&run, &workflow.steps, graph.as_ref()) {
                Some(mut checkpoint) => {
                    checkpoint.seq = 1;
                    self.deps().checkpoints.commit(&checkpoint).await.map_err(Error::internal)?;
                    Command::Recover
                }
                // Every step was done; only the final status is missing.
                None => {
                    writer.edit(|run| show_ended(run, RunStatus::Completed, None)).await?;
                    self.finalise(&writer, &workflow, None).await?;
                    return Ok(true);
                }
            }
        };
        self.launch(run, workflow, command, turn);
        Ok(true)
    }

    /// A value leaves the mailbox after it is committed. One that is in both
    /// places would answer the next question of its step, too.
    async fn drop_taken_mail(&self, checkpoint: &Checkpoint) -> Result<()> {
        for (step, value) in self.0.mailbox.all(&checkpoint.run_id).await? {
            if checkpoint.tokens.iter().any(|token| token.node == step && token.resume.as_ref() == Some(&value)) {
                self.0.mailbox.remove(&checkpoint.run_id, &step).await?;
            }
        }
        Ok(())
    }

    /// Give up a run that keeps taking its server down, and stop its workflow
    /// from starting more of them.
    async fn quarantine(&self, candidate: &Run) -> Result<()> {
        let Some(run) = self.claim(&candidate.id, false).await? else { return Ok(()) };
        let attempts = candidate.recovery_attempts;
        let error = format!(
            "auto-failed: crashed the server on {attempts} consecutive recoveries (workflow '{}' disabled to prevent \
             a restart loop)",
            run.graph_id
        );
        tracing::error!(run = %run.id, %error, "giving a run up");
        let disabled = |stored: Option<&WorkflowDefinition>| {
            let workflow = stored.filter(|workflow| workflow.enabled)?.clone();
            Some(WorkflowDefinition { enabled: false, updated_at: Utc::now(), ..workflow })
        };
        change_stored(&*self.deps().workflows, &run.graph_id, disabled).await?;
        let writer = RunWriter::new(Arc::clone(&self.deps().runs), &run);
        match self.definition_of(&run).await? {
            Some(workflow) => self.end_failed(&writer, &workflow, run.current_step.as_deref(), &error).await,
            None => {
                writer.edit(|run| show_ended(run, RunStatus::Failed, Some(&error))).await?;
                self.end_turn(&run).await;
                self.release(&writer, false).await;
                Ok(())
            }
        }
    }

    // ── leaving ─────────────────────────────────────────────────────────

    /// Stop executing, waiting at most `patience`, and end the leases, so that
    /// peers continue the runs at once. No run can be started afterwards.
    pub async fn shutdown(&self, patience: Duration) {
        self.0.closing.cancel();
        for active in self.active().values() {
            active.handle.stop();
        }
        self.0.tasks.close();
        if tokio::time::timeout(patience, self.0.tasks.wait()).await.is_ok() {
            return;
        }
        let stuck: Vec<_> = self.active().drain().collect();
        join_all(stuck.into_iter().map(|(run_id, active)| async move {
            active.lost.cancel();
            let store = Arc::clone(&self.deps().runs);
            self.release(&RunWriter { store, run_id, epoch: active.epoch }, true).await;
        }))
        .await;
    }
}
