use std::sync::Arc;

use async_trait::async_trait;
use carrier_core::interrupt::{Decision, Resume};
use carrier_core::ports::{MaintenanceJob, RunResumer};
use carrier_core::{json, Error, Object, Result, Value};
use chrono::{SecondsFormat, Utc};

use super::case::{ApprovalCase, CaseStatus, DecisionSource, Surface};
use super::service::{ApprovalService, Reviewer};

/// Answers cases and moves the runs that wait on them: a case marked approved
/// while its run stays suspended would be a deletion everyone believes
/// happened.
///
/// As the maintenance job `approvals.settle` it does the same for what only
/// time decides: veto windows that have passed, tool calls that waited too
/// long and cases whose run is gone.
pub struct ApprovalDesk {
    cases: Arc<ApprovalService>,
    runs: Arc<dyn RunResumer>,
}

impl ApprovalDesk {
    pub fn new(cases: Arc<ApprovalService>, runs: Arc<dyn RunResumer>) -> Self {
        Self { cases, runs }
    }

    /// Approve or reject a pending case. [`Error::Conflict`] when it is closed
    /// already or its run no longer waits.
    pub async fn answer(&self, id: &str, approved: bool, by: Reviewer, reason: &str) -> Result<ApprovalCase> {
        let mut case = self.cases.get(id).await?.ok_or_else(|| Error::not_found("Approval case", id))?;
        let closed = |status: CaseStatus| Error::Conflict(format!("Approval case is already {}", status.as_str()));
        if case.status != CaseStatus::Pending {
            return Err(closed(case.status));
        }
        if case.surface != Surface::Workflow || case.run_id.is_empty() {
            if let Some(case) = self.cases.decide(id, approved, &by, reason).await? {
                return Ok(case);
            }
            let now = self.cases.get(id).await?.map_or(CaseStatus::Cancelled, |case| case.status);
            return Err(closed(now));
        }
        // The resumed step records the decision, with whoever is named here.
        let decision = Decision {
            approved,
            reason: Some(reason.to_owned()).filter(|r| !r.is_empty()),
            approver_name: Some(by.name).filter(|n| !n.is_empty()),
            approver_id: Some(by.id).filter(|i| !i.is_empty()),
            approver_source: json!(by.source).as_str().map(str::to_owned),
            decided_at: Some(Utc::now().to_rfc3339_opts(SecondsFormat::Micros, true)),
            ..Decision::default()
        };
        match self.runs.resume(&case.run_id, case.step_id.as_deref(), Resume::Decision(decision)).await {
            Ok(()) => {
                case.status = if approved { CaseStatus::Approved } else { CaseStatus::Rejected };
                Ok(case)
            }
            Err(error @ (Error::Conflict(_) | Error::NotFound(_))) if self.run_is_over(&case).await? => {
                self.cases.abandon(id, &format!("The run stopped before the decision — {error}")).await?;
                Err(Error::Conflict(format!("{error}. This case cannot be answered any more and has been cancelled.")))
            }
            Err(error) => Err(error),
        }
    }

    /// Cancel what the meta-LLM approved; its run goes on at once without the
    /// call. `None` when the veto window is closed.
    pub async fn veto(&self, id: &str, by: &str) -> Result<Option<ApprovalCase>> {
        let Some(case) = self.cases.veto(id, by).await? else { return Ok(None) };
        if case.held {
            if let Err(error) = self.release(&case).await {
                tracing::warn!(case = case.id, %error, "the run of a vetoed case goes on with the next settling pass");
            }
        }
        Ok(Some(case))
    }

    async fn run_is_over(&self, case: &ApprovalCase) -> Result<bool> {
        Ok(self.runs.status(&case.run_id).await?.is_none_or(|status| status.is_terminal()))
    }

    /// Resume a run that was held for the veto window.
    async fn release(&self, case: &ApprovalCase) -> Result<()> {
        let decision = Decision {
            approved: case.status == CaseStatus::Approved,
            reason: Some(case.reason.clone()),
            approver_name: Some(case.decided_by_name.clone()),
            approver_source: json!(DecisionSource::MetaLlm).as_str().map(str::to_owned),
            ..Decision::default()
        };
        self.runs.resume(&case.run_id, case.step_id.as_deref(), Resume::Decision(decision)).await
    }
}

#[async_trait]
impl MaintenanceJob for ApprovalDesk {
    fn name(&self) -> &'static str {
        "approvals.settle"
    }

    fn description(&self) -> &'static str {
        "Continue runs whose veto window has passed, expire unanswered tool calls and close cases of ended runs"
    }

    async fn run(&self, _: Object) -> Result<Value> {
        let (mut resumed, mut expired, mut abandoned, mut errors) = (0, 0, 0, 0);
        for case in self.cases.find("held", json!(true)).await? {
            if case.is_vetoable(Utc::now()) {
                continue;
            }
            match self.release(&case).await {
                Ok(()) => resumed += 1,
                Err(_) if self.run_is_over(&case).await? => drop(self.cases.let_go(case).await?),
                Err(error) => {
                    errors += 1;
                    tracing::warn!(case = case.id, run = case.run_id, %error, "cannot continue a held run");
                }
            }
        }
        for case in self.cases.find("status", json!(CaseStatus::Pending)).await? {
            if case.surface == Surface::Mcp {
                let now = self.cases.check(&case.id).await?;
                expired += u32::from(now.is_some_and(|case| case.status == CaseStatus::Expired));
            } else if !case.run_id.is_empty() && self.run_is_over(&case).await? {
                let closed = self.cases.abandon(&case.id, "The run ended before a decision").await?;
                abandoned += u32::from(closed.is_some());
            }
        }
        Ok(json!({ "resumed": resumed, "expired": expired, "abandoned": abandoned, "errors": errors }))
    }
}
