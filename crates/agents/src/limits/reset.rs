//! Reads "when does it reset" out of an error message.

use std::sync::LazyLock;

use chrono::{
    DateTime, Datelike, Days, FixedOffset, MappedLocalTime, NaiveDate, NaiveDateTime, NaiveTime, TimeDelta, TimeZone,
    Utc,
};
use regex::{Captures, Regex};
use serde::{Deserialize, Serialize};

use crate::text::{pattern, plain_punctuation};

/// How a reset time was found.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResetSource {
    Unix,
    RetryAfter,
    Iso,
    Relative,
    Clock,
    /// The runtime gave no time: the retry interval applies.
    Retry,
    /// Reported by the adapter as data, or stored by an older version.
    #[serde(other)]
    Unknown,
}

static UNIX: LazyLock<Regex> = LazyLock::new(|| pattern(r"(?:\||resets?_?at\W{0,4}|reset\W{0,4})(\d{10})(?:\D|$)"));
static RETRY_AFTER: LazyLock<Regex> = LazyLock::new(|| pattern(r"retry[-_ ]after\W{0,4}(\d+(?:\.\d+)?)"));
static RETRY_AFTER_DATE: LazyLock<Regex> = LazyLock::new(|| {
    pattern(r"retry[-_ ]after\W{0,4}([A-Z][a-z]{2}, \d{1,2} [A-Z][a-z]{2} \d{4} \d{2}:\d{2}:\d{2} GMT)")
});
static ISO: LazyLock<Regex> = LazyLock::new(|| {
    pattern(
        r"(?:reset|try again|retry|until|after|available)[^0-9]{0,40}(\d{4}-\d{2}-\d{2}[T ]\d{2}:\d{2}(?::\d{2}(?:\.\d+)?)?(?:Z|[+-]\d{2}:?\d{2})?)",
    )
});
static RELATIVE: LazyLock<Regex> = LazyLock::new(|| {
    pattern(
        r"(?:try again|retry|resets?|available(?: again)?|wait)\s+(?:in|after)\s+((?:(?:\d+(?:\.\d+)?)\s*(?:seconds?|secs?|s|minutes?|mins?|m|hours?|hrs?|h|days?|d)\b(?:\s*(?:,|and)?\s*)?)+)",
    )
});
static AMOUNT: LazyLock<Regex> = LazyLock::new(|| pattern(r"(\d+(?:\.\d+)?)\s*([smhd])"));
static CLOCK: LazyLock<Regex> = LazyLock::new(|| {
    pattern(
        r"(?:try again at|resets?(?:\s+at)?|available(?:\s+again)?\s+at|until)\s+(?:(?P<mon>[A-Za-z]{3})[a-z]*\.?\s+(?P<day>\d{1,2})(?:st|nd|rd|th)?,?\s*(?:(?P<year>\d{4})\s*)?(?:,?\s*at\s+)?)?(?P<time>(?P<h>\d{1,2})(?::(?P<m>\d{2}))?\s*(?P<ampm>[ap]\.?m\.?)?)(?:\s*\((?P<tz>[^)]{1,40})\)|\s+(?P<tz2>UTC[+-]\d{1,2}|[A-Z]{2,5})\b)?",
    )
});
static OFFSET: LazyLock<Regex> = LazyLock::new(|| pattern(r"^(?:UTC|GMT)\s*([+-]\d{1,2})(?::?(\d{2}))?$"));

const MONTHS: [&str; 12] = ["jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec"];

/// Abbreviations the time zone database does not know, in minutes east of UTC.
const ABBREVIATIONS: &[(&str, i32)] = &[
    ("UTC", 0),
    ("GMT", 0),
    ("Z", 0),
    ("WET", 0),
    ("WEST", 60),
    ("BST", 60),
    ("CET", 60),
    ("CEST", 120),
    ("EET", 120),
    ("EEST", 180),
    ("MSK", 180),
    ("IST", 330),
    ("JST", 540),
    ("KST", 540),
    ("AEST", 600),
    ("AEDT", 660),
    ("EST", -300),
    ("EDT", -240),
    ("CST", -360),
    ("CDT", -300),
    ("MST", -420),
    ("MDT", -360),
    ("PST", -480),
    ("PDT", -420),
];

#[derive(Debug, Clone, Copy)]
enum Zone {
    Fixed(FixedOffset),
    Named(chrono_tz::Tz),
}

impl Zone {
    const UTC: Self = Self::Named(chrono_tz::Tz::UTC);

    /// An IANA name, an abbreviation or `UTC+2`.
    fn parse(name: &str) -> Option<Self> {
        let name = name.trim();
        let upper = name.to_uppercase();
        let fixed = |minutes: i32| FixedOffset::east_opt(minutes * 60).map(Self::Fixed);
        if let Some((_, minutes)) = ABBREVIATIONS.iter().find(|(a, _)| *a == upper) {
            return fixed(*minutes);
        }
        if let Some(m) = OFFSET.captures(&upper) {
            let hours: i32 = m[1].parse().ok()?;
            let minutes: i32 = m.get(2).map_or(Ok(0), |g| g.as_str().parse()).ok()?;
            return fixed(hours * 60 + if m[1].starts_with('-') { -minutes } else { minutes });
        }
        name.parse().ok().map(Self::Named)
    }

    fn local(self, at: DateTime<Utc>) -> NaiveDateTime {
        match self {
            Self::Fixed(z) => at.with_timezone(&z).naive_local(),
            Self::Named(z) => at.with_timezone(&z).naive_local(),
        }
    }

    fn utc(self, local: NaiveDateTime) -> Option<DateTime<Utc>> {
        fn earliest<Z: TimeZone>(at: MappedLocalTime<DateTime<Z>>) -> Option<DateTime<Utc>> {
            at.earliest().map(|at| at.with_timezone(&Utc))
        }
        match self {
            Self::Fixed(z) => earliest(z.from_local_datetime(&local)),
            // An hour skipped by daylight saving does not exist: read it as the next one.
            Self::Named(z) => earliest(z.from_local_datetime(&local))
                .or_else(|| earliest(z.from_local_datetime(&(local + TimeDelta::hours(1))))),
        }
    }
}

/// When `text` says the limit resets. A clock time is its next occurrence in
/// the zone it names, else in `tz`, else in UTC.
pub fn reset_time(text: &str, now: DateTime<Utc>, tz: Option<&str>) -> Option<(DateTime<Utc>, ResetSource)> {
    let text = plain_punctuation(text);
    if let Some(at) = UNIX.captures(&text).and_then(|m| DateTime::from_timestamp(m[1].parse().ok()?, 0)) {
        return Some((at, ResetSource::Unix));
    }
    if let Some(at) = retry_after(&text, now) {
        return Some((at, ResetSource::RetryAfter));
    }
    if let Some(at) = ISO.captures(&text).and_then(|m| parse_iso(&m[1])) {
        return Some((at, ResetSource::Iso));
    }
    if let Some(at) = RELATIVE.captures(&text).and_then(|m| after_seconds(now, span_seconds(&m[1]))) {
        return Some((at, ResetSource::Relative));
    }
    clock_time(&text, now, tz).map(|at| (at, ResetSource::Clock))
}

fn after_seconds(now: DateTime<Utc>, seconds: f64) -> Option<DateTime<Utc>> {
    // Longer than a year is a misread number, not a reset.
    (seconds > 0.0 && seconds < 366.0 * 86400.0).then(|| now + TimeDelta::milliseconds((seconds * 1000.0) as i64))
}

/// The header's bare number of seconds or HTTP date. "retry after 2 hours" is
/// relative and "after 4:42" a clock time, so a unit or colon rules it out.
fn retry_after(text: &str, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    if let Some(m) = RETRY_AFTER.captures(text).and_then(|c| c.get(1)) {
        let rest = text[m.end()..].trim_start();
        if !rest.starts_with(|c: char| c == ':' || c.is_ascii_alphanumeric()) {
            return after_seconds(now, m.as_str().parse().ok()?);
        }
    }
    let m = RETRY_AFTER_DATE.captures(text)?;
    DateTime::parse_from_rfc2822(&m[1]).ok().map(|at| at.with_timezone(&Utc))
}

fn parse_iso(text: &str) -> Option<DateTime<Utc>> {
    let text = text.replacen(' ', "T", 1);
    if let Ok(at) = DateTime::parse_from_rfc3339(&text) {
        return Some(at.with_timezone(&Utc));
    }
    ["%Y-%m-%dT%H:%M:%S%.f%#z", "%Y-%m-%dT%H:%M%#z"]
        .iter()
        .find_map(|f| DateTime::parse_from_str(&text, f).ok().map(|at| at.with_timezone(&Utc)))
        .or_else(|| {
            let naive = text.trim_end_matches(['Z', 'z']);
            ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%dT%H:%M"]
                .iter()
                .find_map(|f| NaiveDateTime::parse_from_str(naive, f).ok().map(|at| at.and_utc()))
        })
}

fn span_seconds(span: &str) -> f64 {
    AMOUNT
        .captures_iter(span)
        .map(|m| {
            let unit = match m[2].to_ascii_lowercase().as_str() {
                "s" => 1.0,
                "m" => 60.0,
                "h" => 3600.0,
                _ => 86400.0,
            };
            m[1].parse::<f64>().unwrap_or(0.0) * unit
        })
        .sum()
}

fn clock_time(text: &str, now: DateTime<Utc>, tz: Option<&str>) -> Option<DateTime<Utc>> {
    let mut start = 0;
    while let Some(m) = CLOCK.captures_at(text, start) {
        let named = m.name("tz").or(m.name("tz2")).and_then(|z| Zone::parse(z.as_str()));
        let zone = named.or_else(|| tz.and_then(Zone::parse)).unwrap_or(Zone::UTC);
        let end = m.name("time").map_or(start, |t| t.end());
        // "12:30:15" or "2026-…" is no clock time of this form.
        if !text[end..].starts_with(|c: char| c == ':' || c.is_ascii_digit()) {
            if let Some(at) = occurrence(&m, zone, now) {
                return Some(at);
            }
        }
        start = end.max(start + 1);
        while !text.is_char_boundary(start) {
            start += 1;
        }
    }
    None
}

fn occurrence(m: &Captures<'_>, zone: Zone, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    let mut hour: u32 = m["h"].parse().ok()?;
    let minute: u32 = m.name("m").map_or(Ok(0), |g| g.as_str().parse()).ok()?;
    match m.name("ampm") {
        Some(_) if !(1..=12).contains(&hour) => return None,
        Some(half) => hour = hour % 12 + if half.as_str().starts_with(['p', 'P']) { 12 } else { 0 },
        // A bare number ("resets 5") is not a time.
        None if m.name("m").is_none() => return None,
        None => {}
    }
    let time = NaiveTime::from_hms_opt(hour, minute, 0)?;
    let local_now = zone.local(now);
    let month = m.name("mon").and_then(|mon| {
        let mon = mon.as_str().to_ascii_lowercase();
        (1u32..).zip(MONTHS).find(|(_, name)| *name == mon).map(|(i, _)| i)
    });
    let local = match month {
        Some(month) => {
            let day = m["day"].parse().ok()?;
            let year = m.name("year").and_then(|y| y.as_str().parse().ok());
            let at = NaiveDate::from_ymd_opt(year.unwrap_or(local_now.year()), month, day)?.and_time(time);
            if year.is_none() && at < local_now - TimeDelta::days(1) {
                at.with_year(at.year() + 1)?
            } else {
                at
            }
        }
        None => {
            let at = local_now.date().and_time(time);
            if at <= local_now - TimeDelta::minutes(1) {
                at.checked_add_days(Days::new(1))?
            } else {
                at
            }
        }
    };
    zone.utc(local)
}
