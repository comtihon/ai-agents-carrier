use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use carrier_core::interrupt::Decision;
use carrier_core::model::{Run, Subject, WorkflowDefinition};
use carrier_core::ports::{Messaging, OperationInfo, Repository, RunListener};
use carrier_core::{json, Error, Object, Result, Value};
use chrono::{TimeDelta, Utc};
use uuid::Uuid;

use super::case::{
    as_texts, history_key, Advice, ApprovalCase, CaseStatus, ChangePlan, DecisionSource, MetaLlmVerdict, Surface,
};
use super::{advice, announce};
use crate::meta_llm::MetaLlm;

/// Past cases the meta-LLM is shown: enough for the streak, still cheap.
const HISTORY_WINDOW: usize = 25;

#[derive(Debug, Clone)]
pub struct ApprovalConfig {
    /// Identical human decisions in a row after which the meta-LLM decides.
    pub auto_decide_threshold: usize,
    /// Human approvals a write computed by generated code needs before that.
    pub generated_write_probation: usize,
    /// How long people can cancel what the meta-LLM approved.
    pub veto_window: Duration,
    /// How long an agent's tool call waits for an answer.
    pub wait_timeout: Duration,
    /// How often such a call looks for it.
    pub poll: Duration,
    /// Chat channel for cases; without one they show in the UI only.
    pub channel: Option<String>,
}

impl Default for ApprovalConfig {
    fn default() -> Self {
        Self {
            auto_decide_threshold: 10,
            generated_write_probation: 5,
            veto_window: Duration::from_secs(60),
            wait_timeout: Duration::from_secs(3600),
            poll: Duration::from_secs(3),
            channel: None,
        }
    }
}

/// A destructive call that needs a decision.
#[derive(Debug, Clone, Default)]
pub struct NewCase {
    pub surface: Surface,
    pub workflow_id: String,
    pub run_id: String,
    pub step_id: Option<String>,
    /// See [`new_case_id`]. Opening an id again returns the case it has, as
    /// long as it is about the same change.
    pub id: Option<String>,
    pub agent_id: String,
    pub source: String,
    pub operation: String,
    pub info: OperationInfo,
    pub params: Object,
    pub plan: ChangePlan,
}

/// An id for a case that is about to be opened.
pub fn new_case_id() -> String {
    format!("apr_{}", &Uuid::new_v4().simple().to_string()[..16])
}

impl NewCase {
    fn into_case(self) -> ApprovalCase {
        ApprovalCase {
            id: self.id.unwrap_or_else(new_case_id),
            history_key: history_key(&self.workflow_id, &self.source, &self.operation),
            surface: self.surface,
            workflow_id: self.workflow_id,
            run_id: self.run_id,
            step_id: self.step_id,
            agent_id: self.agent_id,
            datasource_name: Some(self.info.source_name).filter(|n| !n.is_empty()).unwrap_or(self.source.clone()),
            datasource_id: self.source,
            operation: self.operation,
            method: self.info.method,
            endpoint: self.plan.targets.first().cloned().unwrap_or_default(),
            targets: self.plan.targets,
            params: self.params,
            affected_rows: self.plan.affected_rows,
            affected_sample: as_texts(&self.plan.sample),
            affected_rows_label: self.plan.rows_label,
            change_kind: self.plan.change_kind,
            details: self.plan.details,
            created_at: Utc::now(),
            updated_at: Utc::now(),
            ..ApprovalCase::default()
        }
    }
}

/// Who decided, and where.
#[derive(Debug, Clone, Default)]
pub struct Reviewer {
    pub name: String,
    pub id: String,
    pub source: DecisionSource,
}

/// The approvals somebody may answer, who may not answer all.
#[derive(Debug, Clone, Default)]
pub struct ApproverScope {
    /// Every one of these workflows.
    pub workflows: BTreeSet<String>,
    /// And those that name them.
    pub person: Option<Subject>,
}

impl ApproverScope {
    pub fn covers(&self, case: &ApprovalCase) -> bool {
        self.workflows.contains(&case.workflow_id)
            || self.person.as_ref().is_some_and(|person| person.is_named(&case.approvers))
    }
}

/// Which cases a listing shows.
#[derive(Debug, Clone, Default)]
pub struct CaseFilter {
    pub status: Option<CaseStatus>,
    pub workflow_id: Option<String>,
    pub datasource_id: Option<String>,
    pub run_id: Option<String>,
    /// Workflows and data sources the caller may not see.
    pub hidden_workflows: Vec<String>,
    pub hidden_datasources: Vec<String>,
    /// `None`: whoever asks may answer them all.
    pub scope: Option<ApproverScope>,
}

/// Past decisions of one bucket, newest first.
#[derive(Debug, Clone)]
pub struct History {
    pub key: String,
    pub cases: Vec<ApprovalCase>,
    pub streak: usize,
    pub streak_decision: Option<CaseStatus>,
    pub threshold: usize,
}

/// Opens, decides and remembers approval cases.
pub struct ApprovalService {
    cases: Arc<dyn Repository<ApprovalCase>>,
    workflows: Arc<dyn Repository<WorkflowDefinition>>,
    meta_llm: Option<MetaLlm>,
    chat: Option<Arc<dyn Messaging>>,
    pub(super) config: ApprovalConfig,
}

impl ApprovalService {
    pub fn new(
        cases: Arc<dyn Repository<ApprovalCase>>,
        workflows: Arc<dyn Repository<WorkflowDefinition>>,
        meta_llm: Option<MetaLlm>,
        chat: Option<Arc<dyn Messaging>>,
        config: ApprovalConfig,
    ) -> Self {
        Self { cases, workflows, meta_llm, chat, config }
    }

    pub async fn get(&self, id: &str) -> Result<Option<ApprovalCase>> {
        self.cases.get(id).await
    }

    /// Newest first, with the total count.
    pub async fn list(&self, filter: &CaseFilter, limit: usize, offset: usize) -> Result<(Vec<ApprovalCase>, usize)> {
        let mut query = Object::new();
        let named = [
            ("workflow_id", &filter.workflow_id),
            ("datasource_id", &filter.datasource_id),
            ("run_id", &filter.run_id),
        ];
        for (field, value) in named {
            if let Some(value) = value {
                query.insert(field.into(), value.as_str().into());
            }
        }
        let mut cases = self.cases.find(query).await?;
        cases.retain(|case| {
            filter.status.is_none_or(|status| case.status == status)
                && !filter.hidden_workflows.contains(&case.workflow_id)
                && !filter.hidden_datasources.contains(&case.datasource_id)
                && filter.scope.as_ref().is_none_or(|scope| scope.covers(case))
        });
        cases.sort_by_key(|case| std::cmp::Reverse(case.created_at));
        let total = cases.len();
        Ok((cases.into_iter().skip(offset).take(limit).collect(), total))
    }

    /// Decisions of people and the meta-LLM on one operation in one workflow.
    /// Calls somebody confirmed to themselves in the editor do not count.
    pub async fn history(&self, workflow_id: &str, source: &str, operation: &str, limit: usize) -> Result<History> {
        let key = history_key(workflow_id, source, operation);
        let mut cases = self.cases.find(Object::from_iter([("history_key".to_owned(), json!(key))])).await?;
        cases.retain(|case| {
            matches!(case.status, CaseStatus::Approved | CaseStatus::Rejected) && case.surface != Surface::TryRun
        });
        cases.sort_by_key(|case| std::cmp::Reverse(case.decided_at.unwrap_or(case.created_at)));
        cases.truncate(limit);
        let (streak_decision, streak) = advice::streak(&cases);
        Ok(History { key, cases, streak, streak_decision, threshold: self.config.auto_decide_threshold })
    }

    /// Store a case and announce it. It comes back pending, or already decided
    /// by the meta-LLM; an approval is then open to a veto until
    /// `veto_deadline`, which the caller must let pass.
    pub async fn open(&self, new: NewCase) -> Result<ApprovalCase> {
        let generated_write = new.info.generated_write;
        let mut case = new.into_case();
        match self.cases.get(&case.id).await? {
            // The run counted as ended in between and goes on after all.
            Some(earlier) if earlier.is_abandoned() => {}
            Some(earlier) if earlier.params == case.params && earlier.affected_rows == case.affected_rows => {
                return self.announce(earlier).await;
            }
            // Nobody has seen this change: an answer to another one is none.
            Some(_) => case.id = new_case_id(),
            None => {}
        }
        let workflow = if case.workflow_id.is_empty() { None } else { self.workflows.get(&case.workflow_id).await? };
        case.workflow_name = workflow.as_ref().map(|w| w.name.clone()).unwrap_or_default();
        let approvers = workflow.as_ref().map(|w| w.approvers_of(case.step_id.as_deref().unwrap_or_default()));
        case.approvers = approvers.unwrap_or_default();
        if workflow.is_some_and(|w| w.use_meta_llm) {
            case.meta_llm = self.consult(&case).await?;
        }
        if case.meta_llm.as_ref().is_some_and(|v| v.autonomous) {
            let probation = if generated_write { self.probation(&case).await? } else { None };
            self.apply_verdict(&mut case, probation);
        }
        self.cases.put(&case).await?;
        self.announce(case).await
    }

    /// Record a call somebody has just confirmed in the editor after seeing
    /// what it affects.
    pub async fn record_confirmed(&self, new: NewCase, by: Reviewer) -> Result<ApprovalCase> {
        let mut case = NewCase { surface: Surface::TryRun, id: None, ..new }.into_case();
        case.status = CaseStatus::Approved;
        case.decision_source = Some(DecisionSource::Ui);
        case.decided_by_name = by.name;
        case.decided_by_id = by.id;
        case.decided_at = Some(Utc::now());
        case.reason = "Confirmed in the data source editor's try run".into();
        self.cases.insert(&case).await?;
        self.announce(case).await
    }

    /// Record a person's answer; `None` when the case was already closed.
    pub async fn decide(&self, id: &str, approved: bool, by: &Reviewer, reason: &str) -> Result<Option<ApprovalCase>> {
        let Some(case) = self.cases.get(id).await?.filter(|c| c.status == CaseStatus::Pending) else { return Ok(None) };
        self.close(answered(case, approved, by, reason), &["pending", "deciding"]).await
    }

    /// The case after its suspended step was resumed with `decision`. Whoever
    /// closed the case first is right; a rejection during the veto window is
    /// a veto.
    pub async fn resolve(&self, id: &str, decision: &Decision) -> Result<ApprovalCase> {
        let case = self.cases.get(id).await?.ok_or_else(|| Error::not_found("approval case", id))?;
        let source = DecisionSource::named(decision.approver_source.as_deref());
        let by = Reviewer {
            name: decision.approver_name.clone().unwrap_or_default(),
            id: decision.approver_id.clone().unwrap_or_default(),
            source,
        };
        let reason = decision.reason.as_deref().unwrap_or_default();
        let closed = if case.status == CaseStatus::Pending || case.is_abandoned() {
            self.close(answered(case, decision.approved, &by, reason), &["pending", "deciding", "cancelled"]).await?
        } else if case.held && !decision.approved && source != DecisionSource::MetaLlm {
            self.veto(id, &by.name).await?
        } else {
            None
        };
        let case = match closed {
            Some(case) => case,
            None => self.cases.get(id).await?.ok_or_else(|| Error::not_found("approval case", id))?,
        };
        self.let_go(case).await
    }

    /// Cancel what the meta-LLM approved while its veto window is open; `None`
    /// when it is not.
    pub async fn veto(&self, id: &str, by: &str) -> Result<Option<ApprovalCase>> {
        let Some(mut case) = self.cases.get(id).await?.filter(|case| case.is_vetoable(Utc::now())) else {
            return Ok(None);
        };
        let who = if by.is_empty() { "a reviewer" } else { by };
        case.status = CaseStatus::Cancelled;
        case.vetoed_by = who.to_owned();
        case.reason = format!("Cancelled by {who} during the veto window");
        case.decided_at = Some(Utc::now());
        self.close(case, &["approved"]).await
    }

    /// Close a case nobody can answer any more; `None` when it was closed.
    pub async fn abandon(&self, id: &str, reason: &str) -> Result<Option<ApprovalCase>> {
        self.give_up(id, CaseStatus::Cancelled, DecisionSource::Api, reason).await
    }

    /// The case as it is now: a tool call that waited too long is expired.
    pub async fn check(&self, id: &str) -> Result<Option<ApprovalCase>> {
        let Some(case) = self.cases.get(id).await? else { return Ok(None) };
        let waited = (Utc::now() - case.created_at).to_std().unwrap_or_default();
        if case.status != CaseStatus::Pending || case.surface != Surface::Mcp || waited < self.config.wait_timeout {
            return Ok(Some(case));
        }
        let reason = format!("No decision within {}s", self.config.wait_timeout.as_secs());
        self.give_up(id, CaseStatus::Expired, DecisionSource::Timeout, &reason).await?;
        self.cases.get(id).await
    }

    /// Wait until a case is settled, for a tool call that has nothing to
    /// suspend. Workflow steps suspend instead.
    pub async fn wait(&self, id: &str) -> Result<ApprovalCase> {
        loop {
            let case = self.check(id).await?.ok_or_else(|| Error::not_found("approval case", id))?;
            if case.is_settled(Utc::now()) {
                return Ok(case);
            }
            tokio::time::sleep(self.config.poll).await;
        }
    }

    /// Mark that a run is suspended until the case's veto deadline. A veto that
    /// came first stays in place and comes back instead.
    pub(crate) async fn hold(&self, mut case: ApprovalCase) -> Result<ApprovalCase> {
        if case.held {
            return Ok(case);
        }
        case.held = true;
        if self.cases.replace_if(&case, "status", &json!(case.status)).await? {
            return Ok(case);
        }
        self.cases.get(&case.id).await?.ok_or_else(|| Error::not_found("approval case", &case.id))
    }

    pub(super) async fn let_go(&self, mut case: ApprovalCase) -> Result<ApprovalCase> {
        if case.held {
            case.held = false;
            self.cases.replace_if(&case, "held", &json!(true)).await?;
        }
        Ok(case)
    }

    pub(super) async fn find(&self, field: &str, value: Value) -> Result<Vec<ApprovalCase>> {
        self.cases.find(Object::from_iter([(field.to_owned(), value)])).await
    }

    async fn give_up(
        &self,
        id: &str,
        status: CaseStatus,
        source: DecisionSource,
        reason: &str,
    ) -> Result<Option<ApprovalCase>> {
        let Some(mut case) = self.cases.get(id).await?.filter(|c| c.status == CaseStatus::Pending) else {
            return Ok(None);
        };
        case.status = status;
        case.decision_source = Some(source);
        case.decided_at = Some(Utc::now());
        case.reason = reason.to_owned();
        self.close(case, &["pending", "deciding"]).await
    }

    /// Store a decision while the stored status is one of `from`, so two
    /// buttons pressed at once cannot both win.
    async fn close(&self, mut case: ApprovalCase, from: &[&str]) -> Result<Option<ApprovalCase>> {
        case.updated_at = Utc::now();
        for status in from {
            if self.cases.replace_if(&case, "status", &json!(status)).await? {
                tracing::info!(
                    case = case.id,
                    status = case.status.as_str(),
                    rows = case.affected_rows,
                    "approval closed"
                );
                self.announce_outcome(&case).await;
                return Ok(Some(case));
            }
        }
        Ok(None)
    }

    /// The meta-LLM's opinion; `None` without past decisions to go by. An
    /// advisor that fails costs the case its advice, never its review.
    async fn consult(&self, case: &ApprovalCase) -> Result<Option<MetaLlmVerdict>> {
        let Some(llm) = &self.meta_llm else { return Ok(None) };
        let history = self.history(&case.workflow_id, &case.datasource_id, &case.operation, HISTORY_WINDOW).await?;
        if history.cases.is_empty() {
            return Ok(None);
        }
        let trusted = history.streak >= history.threshold.max(1);
        let answer = match llm.ask(advice::prompt(case, &history.cases, trusted), 400).await {
            Ok(answer) => answer,
            Err(error) => {
                tracing::warn!(case = case.id, %error, "the meta-LLM gave no advice");
                return Ok(None);
            }
        };
        let (decision, reason) = advice::parse(&answer);
        // Trusted only for the answer the streak contains: a model that
        // disagrees has seen something, so a person decides.
        let follows = matches!(
            (history.streak_decision, decision),
            (Some(CaseStatus::Approved), Advice::Approve) | (Some(CaseStatus::Rejected), Advice::Reject)
        );
        Ok(Some(MetaLlmVerdict {
            decision,
            reason,
            confidence: None,
            model: llm.name().to_owned(),
            autonomous: trusted && follows,
            history_size: history.cases.len(),
            created_at: Utc::now(),
        }))
    }

    /// Why a write computed by generated code still needs a person. Counted
    /// per data source, not per workflow: the risk is in the code.
    async fn probation(&self, case: &ApprovalCase) -> Result<Option<String>> {
        let query = json!({
            "datasource_id": case.datasource_id, "operation": case.operation, "status": CaseStatus::Approved,
        });
        let approved = self.cases.find(query.as_object().cloned().unwrap_or_default()).await?;
        let human = approved.iter().filter(|c| c.decision_source != Some(DecisionSource::MetaLlm)).count();
        let required = self.config.generated_write_probation;
        Ok((human < required).then(|| format!("generated-code write, {human} of {required} human approvals so far")))
    }

    fn apply_verdict(&self, case: &mut ApprovalCase, probation: Option<String>) {
        let Some(verdict) = &mut case.meta_llm else { return };
        if let Some(why) = probation {
            verdict.autonomous = false;
            verdict.reason = format!("{}\n\n[held for review: {why}]", verdict.reason).trim().to_owned();
            return;
        }
        let approved = verdict.decision == Advice::Approve;
        case.status = if approved { CaseStatus::Approved } else { CaseStatus::Rejected };
        case.decision_source = Some(DecisionSource::MetaLlm);
        case.decided_by_name =
            if verdict.model.is_empty() { "meta-LLM".into() } else { format!("meta-LLM ({})", verdict.model) };
        case.decided_at = Some(Utc::now());
        case.reason = verdict.reason.clone();
        let window = TimeDelta::from_std(self.config.veto_window).unwrap_or_default();
        case.veto_deadline = (approved && window > TimeDelta::zero()).then(|| Utc::now() + window);
    }

    /// Post the case unless it was posted. Without a channel the UI still
    /// shows it; a message that cannot be sent never undoes the case.
    async fn announce(&self, mut case: ApprovalCase) -> Result<ApprovalCase> {
        let (Some(chat), Some(channel)) = (&self.chat, self.config.channel.as_deref().filter(|c| !c.is_empty())) else {
            return Ok(case);
        };
        if !case.slack_ts.is_empty() {
            return Ok(case);
        }
        match chat.post(channel, None, announce::message(&case)).await {
            Ok(message) => {
                case.slack_ts = message;
                case.slack_channel = channel.to_owned();
                // Answered in between: that answer is not overwritten.
                self.cases.replace_if(&case, "status", &json!(case.status)).await?;
            }
            Err(error) => tracing::warn!(case = case.id, %error, "cannot announce an approval case"),
        }
        Ok(case)
    }

    async fn announce_outcome(&self, case: &ApprovalCase) {
        let Some(chat) = self.chat.as_ref().filter(|_| !case.slack_ts.is_empty()) else { return };
        let body = json!({ "text": announce::outcome(case) });
        if let Err(error) = chat.post(&case.slack_channel, Some(&case.slack_ts), body).await {
            tracing::warn!(case = case.id, %error, "cannot announce the outcome of an approval case");
        }
    }
}

fn answered(mut case: ApprovalCase, approved: bool, by: &Reviewer, reason: &str) -> ApprovalCase {
    case.status = if approved { CaseStatus::Approved } else { CaseStatus::Rejected };
    case.decision_source = Some(by.source);
    case.decided_by_name = by.name.clone();
    case.decided_by_id = by.id.clone();
    case.decided_at = Some(Utc::now());
    case.reason = reason.to_owned();
    case
}

/// A run that is over cannot act on an answer: its open cases leave the queue.
#[async_trait]
impl RunListener for ApprovalService {
    async fn ended(&self, run: &Run) -> Result<()> {
        for case in self.find("run_id", json!(run.id)).await? {
            if case.held {
                self.let_go(case).await?;
            } else if case.status == CaseStatus::Pending {
                self.abandon(&case.id, &format!("The run ended ({}) before a decision", json!(run.status))).await?;
            }
        }
        Ok(())
    }
}
