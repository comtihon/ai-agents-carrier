//! When a `cron` step fires.

use std::fmt;
use std::str::FromStr;
use std::time::Duration;

use carrier_core::Value;
use chrono::{DateTime, SubsecRound, TimeDelta, Utc};
use chrono_tz::Tz;
use croner::Cron;

use crate::fields::as_number;

/// Missed fires looked through before giving up on finding the latest.
const MAX_COALESCE: usize = 10_000;

/// The times of a schedule. [`fmt::Display`] changes when they do.
#[derive(Debug, Clone)]
pub enum Timing {
    Cron {
        expression: String,
        cron: Box<Cron>,
        zone: Tz,
    },
    /// A fixed distance between fires.
    Every(TimeDelta),
}

impl fmt::Display for Timing {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cron { expression, zone, .. } => write!(f, "{expression} {zone}"),
            Self::Every(every) => write!(f, "every {}s", every.num_seconds()),
        }
    }
}

impl Timing {
    /// A standard five-field cron expression: weekdays count from Sunday = 0,
    /// and of two restricted day fields either one suffices.
    pub(super) fn cron(expression: String, zone: Tz) -> Result<Self, String> {
        if expression.split_whitespace().count() != 5 {
            return Err(format!("schedule '{expression}' must have 5 fields, like \"0 9 * * 1-5\""));
        }
        let cron = Cron::from_str(&expression).map_err(|e| format!("schedule '{expression}': {e}"))?;
        Ok(Self::Cron { expression, cron: Box::new(cron), zone })
    }

    /// `15`, `"15"`, `15s`, `5m`, `2h`, `1d`; at least a second.
    pub(super) fn every(value: &Value) -> Result<Self, String> {
        let every = parse_every(value).ok_or_else(|| format!("`every: {value}` is not a duration like 15s, 5m or 2h"));
        every.map(Self::Every)
    }

    /// The first fire strictly after `after`; `None` when there is none.
    pub fn next_after(&self, after: DateTime<Utc>) -> Option<DateTime<Utc>> {
        let after = after.trunc_subsecs(0);
        match self {
            Self::Every(every) => after.checked_add_signed(*every),
            Self::Cron { cron, zone, .. } => {
                let next = cron.find_next_occurrence(&after.with_timezone(zone), false).ok()?;
                Some(next.with_timezone(&Utc))
            }
        }
    }

    /// For a fire planned at `planned` and noticed at `now`: the latest one
    /// that is due, standing for all missed before it, and the next to plan.
    pub fn coalesce(&self, planned: DateTime<Utc>, now: DateTime<Utc>) -> (DateTime<Utc>, Option<DateTime<Utc>>) {
        if matches!(self, Self::Every(_)) {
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
}

fn parse_every(value: &Value) -> Option<TimeDelta> {
    let seconds = as_number(value).or_else(|| {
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
