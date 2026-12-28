use std::time::Duration;

use carrier_core::step::{Step, StepTypeInfo};
use carrier_core::{Error, Result, Value};
use chrono::{DateTime, TimeDelta, Utc};
use chrono_tz::Tz;
use serde::Deserialize;

use super::timing::Timing;
use super::{moved_days, render_request, EventTrigger, TRIGGER_INFO};
use crate::fields;

/// `cron`: starts a run on a schedule.
pub const CRON: EventTrigger = EventTrigger {
    info: StepTypeInfo { name: "cron", label: "Cron Trigger", integration: None, trigger: true },
    default_key: "trigger_info",
    source: TRIGGER_INFO,
    validate: |step| CronConfig::of(step).map(drop),
};

/// Refuses what a `cron` step does not take as its `schedule`.
pub fn check_schedule(schedule: &str) -> Result<()> {
    Timing::cron(schedule.trim().to_owned(), Tz::UTC).map(drop).map_err(Error::Invalid)
}

/// Refuses what is no IANA time zone; a stored `cron` step with one uses UTC.
pub fn check_time_zone(name: &str) -> Result<()> {
    let unknown = |_| Error::Invalid(format!("unknown time zone '{name}', use a name like Europe/Berlin"));
    name.trim().parse::<Tz>().map(drop).map_err(unknown)
}

/// What happens to a fire that is later than the grace period.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Misfire {
    #[default]
    Skip,
    CatchUpOnce,
}

/// The fields as written.
#[derive(Deserialize)]
struct Fields {
    #[serde(default, deserialize_with = "fields::text")]
    schedule: Option<String>,
    /// Instead of `schedule`: a fixed distance, `15s`, `5m`, `2h`.
    #[serde(default)]
    every: Option<Value>,
    /// IANA name.
    #[serde(default, deserialize_with = "fields::text")]
    timezone: Option<String>,
    #[serde(default, deserialize_with = "fields::text")]
    request_template: Option<String>,
    #[serde(default, deserialize_with = "fields::keyword")]
    misfire: Misfire,
    #[serde(default, deserialize_with = "fields::number")]
    misfire_grace_s: Option<f64>,
    #[serde(default, deserialize_with = "fields::number")]
    max_pending: Option<f64>,
}

/// What the scheduler needs to know about a `cron` step.
#[derive(Debug, Clone)]
pub struct CronConfig {
    /// `None`: the step is not scheduled.
    pub timing: Option<Timing>,
    request_template: Option<String>,
    pub misfire: Misfire,
    /// `None` = the deployment's default.
    pub misfire_grace: Option<TimeDelta>,
    /// Skip a fire while this many runs of the step are unfinished; 0 = no limit.
    pub max_pending: u32,
}

impl CronConfig {
    pub fn of(step: &Step) -> Result<Self> {
        let fields: Fields = step.parse()?;
        let zone = || {
            let name = fields.timezone.as_deref().unwrap_or("UTC").trim();
            name.parse().unwrap_or_else(|_| {
                tracing::warn!(step = %step.id, zone = name, "unknown time zone, using UTC");
                Tz::UTC
            })
        };
        let every = fields.every.as_ref().filter(|e| !e.is_null() && e.as_str().is_none_or(|e| !e.trim().is_empty()));
        let timing = match (&fields.schedule, every) {
            (None, None) => Ok(None),
            (Some(_), Some(_)) => Err("set either `schedule` or `every`, not both".into()),
            (None, Some(every)) => Timing::every(every).map(Some),
            (Some(schedule), None) => Timing::cron(schedule.trim().to_owned(), zone()).map(Some),
        };
        let grace = |seconds: f64| TimeDelta::from_std(Duration::try_from_secs_f64(seconds.max(0.0)).ok()?).ok();
        Ok(Self {
            timing: timing.map_err(|what| Error::Invalid(format!("cron step '{}': {what}", step.id)))?,
            request_template: fields.request_template,
            misfire: fields.misfire,
            misfire_grace: fields.misfire_grace_s.and_then(grace),
            max_pending: fields.max_pending.map_or(1, |n| n.max(0.0) as u32),
        })
    }

    /// The `request` of a run fired at `now`.
    pub fn request(&self, workflow_id: &str, now: DateTime<Utc>) -> String {
        match &self.request_template {
            Some(template) => render_request(template, now),
            None => format!("Scheduled run of {workflow_id}"),
        }
    }

    /// Where a schedule stored by carrier 1.x fires on other days than it did
    /// there, one sentence each.
    pub fn moved_days(&self) -> Vec<String> {
        match &self.timing {
            Some(Timing::Cron { expression, cron, .. }) => moved_days::notices(expression, cron),
            Some(Timing::Every(_)) | None => Vec::new(),
        }
    }
}
