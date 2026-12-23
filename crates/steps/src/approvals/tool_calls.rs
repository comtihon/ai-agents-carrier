//! Approvals for calls made outside a workflow step: tools of agents and the
//! data source editor.

use std::time::Duration;

use async_trait::async_trait;
use carrier_core::model::Caller;
use carrier_core::Result;
use carrier_datasources::service::{ApprovalRequest, Approvals, Verdict};
use carrier_datasources::DestructivePlan;

use super::{ApprovalService, CaseStatus, ChangeKind, ChangePlan, DecisionSource, NewCase, Reviewer, Surface};

const POLL: Duration = Duration::from_secs(3);

impl From<DestructivePlan> for ChangePlan {
    fn from(plan: DestructivePlan) -> Self {
        Self {
            affected_rows: plan.affected_rows,
            targets: plan.targets,
            sample: plan.sample,
            rows_label: plan.rows_label,
            change_kind: match plan.change_kind {
                carrier_datasources::ChangeKind::Delete => ChangeKind::Delete,
                carrier_datasources::ChangeKind::Write => ChangeKind::Write,
            },
            details: plan.details,
        }
    }
}

fn new_case(surface: Surface, request: ApprovalRequest) -> NewCase {
    NewCase {
        surface,
        workflow_id: request.workflow_id,
        run_id: request.run_id,
        step_id: None,
        id: None,
        agent_id: request.agent_id,
        source: request.source_id,
        operation: request.operation,
        info: request.info,
        params: request.params,
        plan: request.plan.into(),
    }
}

#[async_trait]
impl Approvals for ApprovalService {
    async fn ask(&self, request: ApprovalRequest) -> Result<Verdict> {
        let opened = self.open(new_case(Surface::Mcp, request)).await?;
        let case = self.wait(&opened.id, POLL).await?;
        Ok(Verdict {
            approved: case.status == CaseStatus::Approved,
            status: case.status.as_str().to_owned(),
            reason: case.reason,
            case_id: case.id,
        })
    }

    async fn record_confirmed(&self, request: ApprovalRequest, by: &Caller) -> Result<()> {
        let subject = by.subject();
        let reviewer = Reviewer {
            name: subject.and_then(|s| s.name.clone().or_else(|| s.email.clone())).unwrap_or_default(),
            id: subject.map(|s| s.id.clone()).unwrap_or_default(),
            source: DecisionSource::Ui,
        };
        self.record_confirmed(new_case(Surface::TryRun, request), reviewer).await.map(drop)
    }
}
