use carrier_core::model::WorkflowDefinition;
use carrier_core::step::Step;
use carrier_core::Result;
use carrier_steps::triggers::{CronConfig, Timing, CRON};
use chrono::{DateTime, Utc};

/// One `cron` trigger of one workflow that has times.
#[derive(Debug, Clone)]
pub struct Schedule {
    pub workflow_id: String,
    pub step_id: String,
    pub timing: Timing,
    pub config: CronConfig,
}

impl Schedule {
    /// `None` for a step without times.
    pub(crate) fn of(workflow_id: &str, step: &Step) -> Result<Option<Self>> {
        if step.kind != CRON.info.name {
            return Ok(None);
        }
        let config = CronConfig::of(step)?;
        let Some(timing) = config.timing.clone() else { return Ok(None) };
        Ok(Some(Self { workflow_id: workflow_id.to_owned(), step_id: step.id.clone(), timing, config }))
    }

    /// `cron:<workflow>:<step>`; the start of every fire's key.
    pub fn id(&self) -> String {
        schedule_id(&self.workflow_id, &self.step_id)
    }

    /// The `request` of a run fired at `now`.
    pub fn request(&self, now: DateTime<Utc>) -> String {
        self.config.request(&self.workflow_id, now)
    }
}

pub(super) fn schedule_id(workflow_id: &str, step_id: &str) -> String {
    format!("cron:{workflow_id}:{step_id}")
}

/// Every schedule `workflow` defines, or what is wrong with one of them.
pub fn schedules_of(workflow: &WorkflowDefinition) -> Result<Vec<Schedule>> {
    workflow.steps.iter().filter_map(|step| Schedule::of(&workflow.id, step).transpose()).collect()
}
