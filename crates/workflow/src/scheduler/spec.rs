//! When a `cron` step fires.

use std::str::FromStr;
use std::time::Duration;

use carrier_core::model::WorkflowDefinition;
use carrier_core::step::Step;
use carrier_core::{Error, Result, Value};
use chrono::{DateTime, SecondsFormat, SubsecRound, TimeDelta, Utc};
use chrono_tz::Tz;
use croner::Cron;
use serde::Deserialize;

/// The step type this scheduler belongs to.
const CRON: &str = "cron";
/// Missed fires looked through before giving up on finding the latest.
const MAX_COALESCE: usize = 10_000;

/// What to do about a fire that is late by more than the grace period.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Misfire {
    Skip,
    CatchUpOnce,
}

#[derive(Debug, Clone)]
enum Timing {
    Cron { cron: Box<Cron>, zone: Tz },
    Every(TimeDelta),
}

/// One `cron` trigger of one workflow.
#[derive(Debug, Clone)]
pub struct Schedule {
    pub workflow_id: String,
    pub step_id: String,
    timing: Timing,
    /// Changes when the times do.
    pub(super) fingerprint: String,
    request_template: String,
    pub misfire: Misfire,
    /// `None` = the deployment's default.
    pub misfire_grace: Option<TimeDelta>,
    /// Skip a fire while this many runs of the step are unfinished; 0 = never.
    pub max_pending: u32,
}

#[derive(Deserialize)]
struct Config {
    /// Five-field cron expression.
    #[serde(default)]
    schedule: Option<String>,
    /// Instead of `schedule`: a fixed distance, `15s`, `5m`, `2h`.
    #[serde(default)]
    every: Option<Value>,
    #[serde(default)]
    timezone: Option<String>,
    #[serde(default)]
    request_template: Option<String>,
    #[serde(default)]
    misfire: Option<String>,
    #[serde(default)]
    misfire_grace_s: Option<Value>,
    #[serde(default)]
    max_pending: Option<Value>,
}

fn number(value: &Value) -> Option<f64> {
    match value {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

/// `15`, `"15"`, `15s`, `5m`, `2h`, `1d`; at least a second.
fn parse_every(value: &Value) -> Option<TimeDelta> {
    let seconds = number(value).or_else(|| {
        let text = value.as_str()?.trim();
        let (amount, unit) = text.split_at_checked(text.len().checked_sub(1)?)?;
        let unit = match unit {
            "s" => 1.0,
            "m" => 60.0,
            "h" => 3600.0,
            "d" => 86_400.0,
            _ => return None,
        };
        Some(amount.trim().parse::<f64>().ok()? * unit)
    })?;
    let every = Duration::try_from_secs_f64(seconds).ok()?.as_secs();
    TimeDelta::try_seconds(i64::try_from(every).ok()?).filter(|every| *every >= TimeDelta::seconds(1))
}

impl Schedule {
    /// The schedule of `step`; `None` when it is no `cron` trigger or has no times.
    pub(crate) fn of(workflow_id: &str, step: &Step) -> Result<Option<Self>> {
        if step.kind != CRON {
            return Ok(None);
        }
        let config: Config = step.parse()?;
        let set = |text: Option<String>| text.map(|t| t.trim().to_owned()).filter(|t| !t.is_empty());
        let invalid = |what: String| Error::Invalid(format!("cron step '{}': {what}", step.id));
        let zone_name = set(config.timezone).unwrap_or_else(|| "UTC".into());
        let (timing, fingerprint) = match (set(config.schedule), config.every.filter(|e| !e.is_null())) {
            (None, None) => return Ok(None),
            (Some(_), Some(_)) => return Err(invalid("set either `schedule` or `every`, not both".into())),
            (None, Some(every)) => {
                let parsed = parse_every(&every);
                let every =
                    parsed.ok_or_else(|| invalid(format!("`every: {every}` is not a duration like 15s, 5m or 2h")))?;
                (Timing::Every(every), format!("every {}s", every.num_seconds()))
            }
            (Some(schedule), None) => {
                if schedule.split_whitespace().count() != 5 {
                    let example = "\"0 9 * * 1-5\"";
                    return Err(invalid(format!("schedule '{schedule}' must have 5 fields, like {example}")));
                }
                let cron = Cron::from_str(&schedule).map_err(|e| invalid(format!("schedule '{schedule}': {e}")))?;
                let zone = zone_name.parse().unwrap_or_else(|_| {
                    tracing::warn!(workflow = workflow_id, step = %step.id, zone = %zone_name, "unknown time zone, using UTC");
                    Tz::UTC
                });
                (Timing::Cron { cron: Box::new(cron), zone }, format!("{schedule} {zone_name}"))
            }
        };
        let grace = config.misfire_grace_s.as_ref().and_then(number).filter(|g| *g >= 0.0);
        Ok(Some(Self {
            workflow_id: workflow_id.to_owned(),
            step_id: step.id.clone(),
            timing,
            fingerprint,
            request_template: config.request_template.unwrap_or_else(|| format!("Scheduled run of {workflow_id}")),
            misfire: match config.misfire.as_deref() {
                Some("catch_up_once") => Misfire::CatchUpOnce,
                _ => Misfire::Skip,
            },
            misfire_grace: grace.and_then(|g| TimeDelta::from_std(Duration::try_from_secs_f64(g).ok()?).ok()),
            max_pending: config.max_pending.as_ref().and_then(number).map_or(1, |n| n.max(0.0) as u32),
        }))
    }

    /// `cron:<workflow>:<step>`; the start of every fire's key.
    pub fn id(&self) -> String {
        format!("{CRON}:{}:{}", self.workflow_id, self.step_id)
    }

    /// The first fire strictly after `after`; `None` when there is none.
    pub fn next_after(&self, after: DateTime<Utc>) -> Option<DateTime<Utc>> {
        let after = after.trunc_subsecs(0);
        match &self.timing {
            Timing::Every(every) => after.checked_add_signed(*every),
            Timing::Cron { cron, zone } => {
                let next = cron.find_next_occurrence(&after.with_timezone(zone), false).ok()?;
                Some(next.with_timezone(&Utc))
            }
        }
    }

    /// For a fire planned at `planned` and noticed at `now`: the latest one
    /// that is due, standing for all missed before it, and the next to plan.
    pub(super) fn coalesce(
        &self,
        planned: DateTime<Utc>,
        now: DateTime<Utc>,
    ) -> (DateTime<Utc>, Option<DateTime<Utc>>) {
        if matches!(self.timing, Timing::Every(_)) {
            return (planned, self.next_after(now));
        }
        let mut fire = planned;
        for _ in 0..MAX_COALESCE {
            match self.next_after(fire) {
                Some(next) if next <= now => fire = next,
                next => return (fire, next),
            }
        }
        (fire, self.next_after(now))
    }

    /// The `request` of a run fired at `now`: `{now}` and `{date}`, in UTC, are
    /// the only placeholders.
    pub fn request(&self, now: DateTime<Utc>) -> String {
        self.request_template
            .replace("{now}", &now.to_rfc3339_opts(SecondsFormat::Micros, false))
            .replace("{date}", &now.format("%Y-%m-%d").to_string())
    }
}

/// Every schedule `workflow` defines, or what is wrong with one of them.
pub fn schedules_of(workflow: &WorkflowDefinition) -> Result<Vec<Schedule>> {
    workflow.steps.iter().filter_map(|step| Schedule::of(&workflow.id, step).transpose()).collect()
}
