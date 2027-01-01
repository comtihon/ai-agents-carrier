//! Continuing suspended steps.

use async_trait::async_trait;
use carrier_core::interrupt::{Decision, Resume, Waiting};
use carrier_core::model::{Caller, Permission, Run, RunStatus, StepStatus};
use carrier_core::ports::RunResumer;
use carrier_core::{Error, Result, Value};
use carrier_graph::{Command, ResumeError};
use carrier_net::mask::masker;
use carrier_steps::notify::request_id;
use chrono::{SecondsFormat, Utc};

use super::admission::Turn;
use super::{document, label, seed, unknown_run, RunService};
use crate::compile::ending_rejection;

const PAUSED: [RunStatus; 3] = [RunStatus::WaitingApproval, RunStatus::WaitingAgent, RunStatus::WaitingQuota];

fn not_awaiting_approval(status: RunStatus) -> Error {
    Error::Conflict(format!("Run is not awaiting approval (status: {})", label(status)))
}

fn is_for_people(waiting: &Waiting) -> bool {
    matches!(waiting, Waiting::Approval { .. } | Waiting::Questions(_))
}

/// See [`RunService::open_decision`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenDecision {
    pub step: String,
    /// Whether it is the caller's to make.
    pub theirs: bool,
    /// Whether approving it takes somebody carrier knows.
    pub needs_login: bool,
}

/// A suspended step, and what an answer calls its request.
pub(super) struct Pending {
    pub step: String,
    pub waiting: Waiting,
    pub request: Option<String>,
}

impl RunService {
    // ── people ──────────────────────────────────────────────────────────

    /// Approve what the run waits for. `corrections` are state keys the
    /// approver changed or, for questions, the answers by index.
    pub async fn approve(&self, caller: &Caller, run_id: &str, decision: Decision) -> Result<Run> {
        self.decide(caller, run_id, None, Decision { approved: true, ..decision }).await
    }

    /// Reject it. The run goes on by its `rejected` route, and ends as
    /// `rejected` unless the step takes a rejection as an instruction.
    pub async fn reject(&self, caller: &Caller, run_id: &str, decision: Decision) -> Result<Run> {
        self.decide(caller, run_id, None, Decision { approved: false, ..decision }).await
    }

    /// Whether the decision `run` waits for, if any, is `caller`'s to make.
    /// Questions may be answered by everybody who sees the run.
    pub async fn may_decide(&self, caller: &Caller, run: &Run) -> Result<bool> {
        Ok(self.open_decision(caller, run).await?.is_none_or(|open| open.theirs))
    }

    /// The decision `run` waits for. For those who decide as somebody else
    /// than they check: hand the step to [`Self::decide_at`], since another
    /// one may be next by then.
    pub async fn open_decision(&self, caller: &Caller, run: &Run) -> Result<Option<OpenDecision>> {
        let Some(Pending { step, waiting, .. }) = self.asked(run, None).await? else { return Ok(None) };
        let needs_login = waiting.needs_login();
        let theirs = match waiting {
            Waiting::Approval { .. } => self.is_approver(caller, run, &step).await?,
            _ => true,
        };
        Ok(Some(OpenDecision { step, theirs, needs_login }))
    }

    /// Approve or reject what `step` waits for, and nothing else.
    pub async fn decide_at(&self, caller: &Caller, run_id: &str, step: &str, decision: Decision) -> Result<Run> {
        self.decide(caller, run_id, Some(step), decision).await
    }

    /// What people are asked next, or what `at` asks them. While a run queues
    /// to go on, some of it may be answered already: that comes last.
    async fn asked(&self, run: &Run, at: Option<&str>) -> Result<Option<Pending>> {
        let mut open = self.pending(run).await?;
        open.retain(|pending| is_for_people(&pending.waiting));
        if let Some(at) = at {
            open.retain(|pending| pending.step == at);
        }
        if open.len() > 1 {
            let mail = self.0.mailbox.all(&run.id).await?;
            open.sort_by_key(|pending| mail.iter().any(|(answered, _)| *answered == pending.step));
        }
        Ok(open.into_iter().next())
    }

    async fn is_approver(&self, caller: &Caller, run: &Run, step: &str) -> Result<bool> {
        let current = self.deps().workflows.get(&run.graph_id).await?;
        // The step as it was started; who answers for the workflow, as it is.
        let mut approvers = self.definition_of(run).await?.map(|w| w.approvers_of(step)).unwrap_or_default();
        approvers.extend(current.iter().flat_map(|workflow| workflow.approvers.iter().cloned()));
        Ok(self.deps().access.can_approve(caller, current.as_ref(), &approvers))
    }

    async fn decide(&self, caller: &Caller, run_id: &str, at: Option<&str>, mut decision: Decision) -> Result<Run> {
        require_control(caller)?;
        let run = self.get(caller, run_id).await?;
        let Pending { step, waiting, request } = self.asked(&run, at).await?.ok_or_else(|| match at {
            Some(step) => already_answered(step),
            None => not_awaiting_approval(run.status),
        })?;
        if matches!(waiting, Waiting::Approval { .. }) && !self.is_approver(caller, &run, &step).await? {
            return Err(Error::Forbidden("You may not decide this approval".into()));
        }
        match decision.request.take() {
            Some(answered) if Some(&answered) != request.as_ref() => return Err(another_request()),
            None if decision.approved && decision.verified && waiting.needs_login() => return Err(unnamed_request()),
            _ => {}
        }
        decision.decided_at.get_or_insert_with(|| Utc::now().to_rfc3339_opts(SecondsFormat::Micros, false));
        let approved = decision.approved;
        let (resume, continues) = match waiting {
            Waiting::Approval { .. } if waiting.lacks_login(&Resume::Decision(decision.clone())) => {
                return Err(needs_login());
            }
            Waiting::Questions(_) => (Resume::Answers { answers: decision.corrections }, false),
            Waiting::Approval { rejection_continues, .. } => (Resume::Decision(decision), rejection_continues),
            Waiting::Agent { .. } | Waiting::Quota(_) => return Err(not_awaiting_approval(run.status)),
        };
        let value = if approved || continues { resume.into_value() } else { ending_rejection(resume) };
        self.deliver(&run, &step, value).await?;
        let mut run = self.deps().runs.get(run_id).await?.ok_or_else(unknown_run)?;
        // The answer is stored, but the step may not have started again yet.
        if run.status == RunStatus::Running && run.step_statuses.get(&step).is_some_and(|s| document::is_open(*s)) {
            run.step_statuses.insert(step, StepStatus::Running);
        }
        Ok(run)
    }

    // ── agents ──────────────────────────────────────────────────────────

    // ── mechanics ───────────────────────────────────────────────────────

    /// The suspended steps of an unfinished run and what each waits for.
    pub(super) async fn waiting(&self, run: &Run) -> Result<Vec<(String, Waiting)>> {
        Ok(self.pending(run).await?.into_iter().map(|pending| (pending.step, pending.waiting)).collect())
    }

    async fn pending(&self, run: &Run) -> Result<Vec<Pending>> {
        if run.status.is_terminal() {
            return Ok(Vec::new());
        }
        match self.deps().checkpoints.load(&run.id).await.map_err(Error::internal)? {
            Some(checkpoint) => checkpoint
                .suspended()
                .map(|(token, interrupt)| {
                    let waiting = Waiting::from_interrupt(interrupt)?;
                    let request = match &waiting {
                        Waiting::Approval { payload, .. } => Some(request_id(token.id, payload)),
                        _ => None,
                    };
                    Ok(Pending { step: token.node.clone(), waiting, request })
                })
                .collect(),
            None => {
                let stored = seed::waiting_from_document(run).into_iter();
                Ok(stored.map(|(step, waiting)| Pending { step, waiting, request: None }).collect())
            }
        }
    }

    /// Hand `value` to `step`, wherever the run is. Returns once it is stored.
    async fn deliver(&self, run: &Run, step: &str, value: Value) -> Result<()> {
        // It is stored before the step sees it, and agents echo what they read.
        let value = masker().mask_known(value);
        if let Some(active) = self.local(&run.id).filter(|active| !active.queued) {
            match active.handle.resume(step, value.clone()).await {
                Ok(()) => return Ok(()),
                Err(ResumeError::NotWaiting) => return Err(already_answered(step)),
                // It paused or ended just now.
                Err(ResumeError::NotExecuting) => {}
            }
        }
        let posted = self.0.mailbox.post(&run.id, step, value).await?;
        // Also for an earlier value: whoever left it may have died before this.
        let woken = self.wake(&run.id).await;
        if !posted {
            return Err(already_answered(step));
        }
        if matches!(woken, Err(Error::NotFound(_))) {
            // Nobody will ever take it.
            self.0.mailbox.remove(&run.id, step).await?;
        }
        woken
    }

    /// Execute a paused run for which a value was left. A run that is
    /// executing elsewhere takes the value itself.
    pub(super) async fn wake(&self, run_id: &str) -> Result<()> {
        let Some(paused) = self.deps().runs.get(run_id).await? else { return Err(unknown_run()) };
        let Some(workflow) = self.definition_of(&paused).await? else {
            return Err(Error::NotFound(format!(
                "Runner for workflow '{}' not found. The run may have been started before a server restart.",
                paused.graph_id
            )));
        };
        if self.deps().runs.transition(run_id, &PAUSED, RunStatus::Running).await?.is_none() {
            let status = self.status(run_id).await?;
            if status.is_none_or(RunStatus::is_terminal) {
                self.0.mailbox.clear(run_id).await?;
                return Err(Error::Conflict(format!(
                    "Run is over (status: {})",
                    status.map(label).unwrap_or_default()
                )));
            }
            return Ok(());
        }
        // The previous executor may not have released its lease yet.
        let Some(run) = self.claim(run_id, true).await? else { return Err(unknown_run()) };
        let checkpoints = &self.deps().checkpoints;
        let mut stood = checkpoints.load(run_id).await.map_err(Error::internal)?;
        if stood.is_none() {
            if let Some((step, waiting)) = seed::waiting_from_document(&paused) {
                let graph = self.deps().compiler.compile(&workflow).ok();
                let checkpoint = seed::suspended_checkpoint(&paused, &workflow.steps, graph.as_ref(), &step, waiting);
                checkpoints.commit(&checkpoint).await.map_err(Error::internal)?;
                stood = Some(checkpoint);
            }
        }
        let mail = self.0.mailbox.all(run_id).await?;
        let command = match mail.into_iter().next() {
            Some((node, value)) => Command::Resume { node, value },
            None => Command::Recover,
        };
        // One that waited for quota keeps the place it had before.
        let since = paused.pause.as_ref().filter(|_| paused.status == RunStatus::WaitingQuota).map(|p| p.since);
        let since = since.unwrap_or_else(Utc::now);
        let turn = stood.map_or(Turn::Queue { since }, |checkpoint| Turn::of_suspended(&checkpoint, since));
        self.launch(run, workflow, command, turn);
        Ok(())
    }
}

fn needs_login() -> Error {
    Error::Forbidden(
        "This approval takes somebody carrier knows: sign in to carrier and answer there, or use the buttons in Slack \
         (SLACK_SIGNING_SECRET has to be set)"
            .into(),
    )
}

fn another_request() -> Error {
    Error::Conflict(
        "This is not what the run asks now, so nothing was decided: open the run in carrier and answer what it shows"
            .into(),
    )
}

fn unnamed_request() -> Error {
    Error::Conflict(
        "This approval does not say which request it is about, so nothing was decided: open the run in carrier and \
         answer there (with the API, send the `approval_request` of the run as `request`)"
            .into(),
    )
}

fn already_answered(step: &str) -> Error {
    Error::Conflict(format!("Step '{step}' was already answered"))
}

/// Controlling a run is a change, whichever surface it comes through.
pub(super) fn require_control(caller: &Caller) -> Result<()> {
    caller.require(Permission::Write).map_err(|_| {
        Error::Forbidden(
            "Missing 'write' permission: controlling a run requires a role that grants write access.".into(),
        )
    })
}

#[async_trait]
impl RunResumer for RunService {
    async fn resume(&self, run_id: &str, step_id: Option<&str>, value: Resume) -> Result<()> {
        let run = self.deps().runs.get(run_id).await?.ok_or_else(unknown_run)?;
        let from_agent = matches!(value, Resume::AgentOutput { .. } | Resume::AgentFailed { .. });
        let waiting = self.waiting(&run).await?;
        let mut suited = waiting.iter().filter(|(step, w)| step_id.is_none_or(|id| id == step) && w.accepts(&value));
        let step = match (suited.next(), suited.next()) {
            (Some((_, waiting)), None) if waiting.lacks_login(&value) => return Err(needs_login()),
            (Some((step, _)), None) => step.clone(),
            (Some(_), Some(_)) => {
                return Err(Error::Conflict(format!("Several steps of run '{run_id}' wait for this; name the step")));
            }
            // An agent may answer before the step that launched it has suspended.
            (None, _) => {
                let early = step_id.or(run.current_step.as_deref());
                match early.filter(|_| from_agent && run.status == RunStatus::Running) {
                    Some(step) => step.to_owned(),
                    None if from_agent => {
                        let status = label(run.status);
                        return Err(Error::Conflict(format!(
                            "Run is not in a state to receive agent output (status={status})"
                        )));
                    }
                    None => {
                        let status = label(run.status);
                        return Err(Error::Conflict(format!(
                            "No step of run '{run_id}' waits for this (status: {status})"
                        )));
                    }
                }
            }
        };
        self.deliver(&run, &step, value.into_value()).await
    }

    async fn status(&self, run_id: &str) -> Result<Option<RunStatus>> {
        Ok(self.deps().runs.get(run_id).await?.map(|run| run.status))
    }
}
