//! Runs in the plan. Each is one item at the top, and its jobs are the items
//! below that: the same for one run as for several.

use carrier_core::model::RunStatus;

use super::ops::MAX_SIZE;
use super::{size_of, ItemStatus, Occasion, Plan, PlanItem};
use crate::run::{RunJob, RunReport, SessionRun};

impl Plan {
    /// Take over what `report` says of `run`. A job that is gone from the run
    /// stays as it was last. False when the plan has no room for it.
    pub(crate) fn follow(&mut self, run: &SessionRun, report: &RunReport, occasion: &Occasion) -> bool {
        let mut next = self.clone();
        let top = next.of_run(&run.run_id, None);
        next.items[top].title.clone_from(&run.title);
        let question = report.asks.iter().find_map(|ask| ask.kind.open_question());
        next.items[top].show(status_of(report.status), report.result.clone(), question);
        let parent = next.items[top].id.clone();
        for RunJob { id, title, agent, status, result, question } in &report.jobs {
            let at = next.of_run(&run.run_id, Some(id));
            let item = &mut next.items[at];
            item.parent = Some(parent.clone());
            item.title.clone_from(title);
            item.agent = Some(agent.clone());
            item.show(*status, result.clone(), question.clone());
        }
        if size_of(&(&next.goal, &next.items)) > MAX_SIZE {
            return false;
        }
        self.replace_with(next, occasion);
        true
    }

    fn of_run(&mut self, run_id: &str, job_id: Option<&str>) -> usize {
        let is_it = |item: &PlanItem| item.run_id.as_deref() == Some(run_id) && item.job_id.as_deref() == job_id;
        if let Some(at) = self.items.iter().position(is_it) {
            return at;
        }
        self.items.push(PlanItem {
            id: (self.items.len() + 1).to_string(),
            run_id: Some(run_id.to_owned()),
            job_id: job_id.map(str::to_owned),
            ..PlanItem::default()
        });
        self.items.len() - 1
    }
}

impl PlanItem {
    /// `text`: what came of it, or why nothing did.
    fn show(&mut self, status: ItemStatus, text: Option<String>, question: Option<String>) {
        self.status = status;
        self.question = question.filter(|_| status == ItemStatus::NeedsHuman);
        let is_cancelled = status == ItemStatus::Cancelled;
        (self.result, self.reason) = if is_cancelled { (None, text) } else { (text, None) };
    }
}

fn status_of(run: RunStatus) -> ItemStatus {
    match run {
        RunStatus::WaitingApproval => ItemStatus::NeedsHuman,
        RunStatus::Completed => ItemStatus::Done,
        RunStatus::Failed | RunStatus::Cancelled | RunStatus::Rejected => ItemStatus::Cancelled,
        _ => ItemStatus::InProgress,
    }
}
