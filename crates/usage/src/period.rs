use carrier_core::{Error, Result};
use chrono::{DateTime, Days, NaiveDate, TimeDelta, Utc};
use serde::Serialize;

use crate::bucket::{full_hour, midnight, Tier};

/// The periods statistics can be asked for.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub enum Period {
    #[serde(rename = "24h")]
    Day,
    #[default]
    #[serde(rename = "7d")]
    Week,
    #[serde(rename = "30d")]
    Month,
}

impl Period {
    pub fn named(name: Option<&str>) -> Result<Self> {
        match name {
            None | Some("") => Ok(Self::default()),
            Some("24h") => Ok(Self::Day),
            Some("7d") => Ok(Self::Week),
            Some("30d") => Ok(Self::Month),
            Some(other) => Err(Error::Invalid(format!("Unknown period '{other}'; expected one of 24h, 7d, 30d"))),
        }
    }

    pub fn until(self, to: DateTime<Utc>) -> Window {
        let hours = match self {
            Self::Day => 24,
            Self::Week => 7 * 24,
            Self::Month => 30 * 24,
        };
        Window { from: full_hour(to - TimeDelta::hours(hours)), to, hourly: self == Self::Day }
    }
}

/// A time to add up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Window {
    /// The start of an hour.
    pub from: DateTime<Utc>,
    pub to: DateTime<Utc>,
    /// Told apart by hour, not by day.
    pub hourly: bool,
}

/// Counters to read together, and the part of them that counts.
pub(crate) struct Part {
    pub tier: Tier,
    pub date: NaiveDate,
    pub from: DateTime<Utc>,
    pub to: DateTime<Utc>,
}

fn next_day(date: NaiveDate) -> NaiveDate {
    date.checked_add_days(Days::new(1)).unwrap_or(NaiveDate::MAX)
}

impl Window {
    /// Whole days from the counters per day, the rest from those per hour.
    pub(crate) fn parts(&self) -> Vec<Part> {
        let Self { from, to, hourly } = *self;
        let hours = |date, from, to| Part { tier: Tier::Hour, date, from, to };
        let days = from.date_naive().iter_days().take_while(|date| *date <= to.date_naive());
        if hourly {
            return days.map(|date| hours(date, from, to)).collect();
        }
        let first = from.date_naive();
        let whole = if from == midnight(from) { from } else { midnight(from) + TimeDelta::days(1) };
        let mut parts = Vec::new();
        if whole != from {
            let end = whole - TimeDelta::nanoseconds(1);
            parts.push(hours(first, from, end.min(to)));
        }
        let mut date = whole.date_naive();
        while date <= to.date_naive() {
            parts.push(Part { tier: Tier::Day, date, from: whole, to });
            let month = date.format("%Y-%m").to_string();
            while date.format("%Y-%m").to_string() == month {
                date = next_day(date);
            }
        }
        parts
    }

    /// The start of every hour or day in it, for charts without gaps.
    pub fn steps(&self) -> Vec<DateTime<Utc>> {
        let (first, step) = match self.hourly {
            true => (self.from, TimeDelta::hours(1)),
            false => (midnight(self.from), TimeDelta::days(1)),
        };
        std::iter::successors(Some(first), |at| Some(*at + step)).take_while(|at| *at <= self.to).collect()
    }

    /// The step `at` belongs to.
    pub fn step_of(&self, at: DateTime<Utc>) -> DateTime<Utc> {
        if self.hourly {
            full_hour(at)
        } else {
            midnight(at)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(text: &str) -> DateTime<Utc> {
        text.parse().unwrap()
    }

    #[test]
    fn a_week_is_whole_days_and_the_rest_of_the_first() {
        let window = Period::Week.until(at("2026-03-03T10:20:00Z"));
        assert_eq!(window.from, at("2026-02-24T10:00:00Z"));
        let parts: Vec<_> = window.parts().iter().map(|p| (p.tier, p.date.to_string(), p.from)).collect();
        let midnight = at("2026-02-25T00:00:00Z");
        assert_eq!(
            parts,
            [
                (Tier::Hour, "2026-02-24".into(), window.from),
                (Tier::Day, "2026-02-25".into(), midnight),
                (Tier::Day, "2026-03-01".into(), midnight),
            ]
        );
        assert_eq!(window.steps().len(), 8);
    }

    #[test]
    fn a_day_is_read_by_the_hour() {
        let window = Period::Day.until(at("2026-03-03T10:20:00Z"));
        assert_eq!(window.parts().len(), 2);
        assert!(window.parts().iter().all(|part| part.tier == Tier::Hour));
        assert_eq!(window.steps().len(), 25);
        assert!(Period::named(Some("1y")).is_err());
        assert_eq!(Period::named(None).unwrap(), Period::Week);
    }

    #[test]
    fn from_midnight_only_days_are_read() {
        let window = Window { from: at("2026-03-01T00:00:00Z"), to: at("2026-03-03T10:20:00Z"), hourly: false };
        assert_eq!(window.parts().len(), 1);
    }
}
