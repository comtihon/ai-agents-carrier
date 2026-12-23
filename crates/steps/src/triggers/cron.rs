use carrier_core::step::{Step, StepTypeInfo};
use carrier_core::Result;
use chrono::{DateTime, Utc};
use serde::Deserialize;

use super::{render_request, EventTrigger, TRIGGER_INFO};
use crate::fields;

/// `cron`: starts a run on a schedule.
pub const CRON: EventTrigger = EventTrigger {
    info: StepTypeInfo { name: "cron", label: "Cron Trigger", integration: None, trigger: true },
    default_key: "trigger_info",
    source: TRIGGER_INFO,
    validate: |step| CronConfig::of(step).map(drop),
};

/// What happens to a fire that is later than the grace period.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Misfire {
    #[default]
    Skip,
    CatchUpOnce,
}

const fn one() -> u32 {
    1
}

/// What the scheduler needs to know about a `cron` step.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct CronConfig {
    /// 5-field cron expression. `None`: the step is not scheduled.
    #[serde(default, deserialize_with = "fields::text")]
    pub schedule: Option<String>,
    /// IANA name; `None` = UTC.
    #[serde(default, deserialize_with = "fields::text")]
    pub timezone: Option<String>,
    #[serde(default, deserialize_with = "fields::text")]
    pub request_template: Option<String>,
    #[serde(default, deserialize_with = "fields::keyword")]
    pub misfire: Misfire,
    /// `None` = the deployment's default.
    #[serde(default, deserialize_with = "fields::seconds")]
    pub misfire_grace_s: Option<f64>,
    /// Skip a fire while this many runs of the step are unfinished; 0 = no limit.
    #[serde(default = "one")]
    pub max_pending: u32,
}

impl CronConfig {
    pub fn of(step: &Step) -> Result<Self> {
        step.parse()
    }

    /// The `request` of a run fired at `now`.
    pub fn request(&self, workflow_id: &str, now: DateTime<Utc>) -> String {
        match &self.request_template {
            Some(template) => render_request(template, now),
            None => format!("Scheduled run of {workflow_id}"),
        }
    }
}
