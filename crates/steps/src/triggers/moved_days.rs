//! Which days a schedule fired on under the scheduler of carrier 1.x.
//!
//! That one counted weekdays from Monday = 0 and wanted a day to match both day
//! fields. Standard cron counts from Sunday = 0, and either field suffices
//! when both are restricted. Only the report on stored definitions uses this.

use std::str::FromStr;

use chrono::{DateTime, Days};
use croner::Cron;

/// Monday first.
type Week = [bool; 7];

const NAMES: [&str; 7] = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];
const LAST: usize = 6;
/// 5 January 1970, a Monday.
const MONDAY: DateTime<chrono::Utc> = DateTime::from_timestamp_nanos(4 * 86_400 * 1_000_000_000);

/// What changed for `expression`, which `cron` was parsed from.
pub(super) fn notices(expression: &str, cron: &Cron) -> Vec<String> {
    let fields: Vec<&str> = expression.split_whitespace().collect();
    let [_, _, month_day, _, weekday] = fields[..] else { return Vec::new() };
    let (before, now) = (old_week(weekday), new_week(weekday));
    let fired = before.map(|week| listed(&week));
    let fires = now.map_or_else(|| format!("'{weekday}'"), |week| listed(&week));

    let mut notices = Vec::new();
    let Some(fired) = fired else {
        notices.push(format!(
            "schedule '{expression}' never fired, because day-of-week '{weekday}' was not accepted; it now fires on \
             {fires}"
        ));
        return notices;
    };
    if before != now {
        notices.push(format!(
            "schedule '{expression}': day-of-week '{weekday}' fired on {fired}, counted from Monday = 0. It now fires \
             on {fires}, counted from Sunday = 0 as in standard cron. To keep the old days write '{}'",
            fired.to_lowercase()
        ));
    }
    if !cron.pattern.is_dom_wildcard() && !cron.pattern.is_dow_wildcard() {
        notices.push(format!(
            "schedule '{expression}' restricts both day-of-month and day-of-week. It fired only on days matching both \
             (day '{month_day}' of the month if that is one of {fired}). It now fires on days matching either (every \
             day '{month_day}' of the month, and every {fires})"
        ));
    }
    notices
}

fn listed(week: &Week) -> String {
    let days: Vec<&str> = NAMES.iter().zip(week).filter(|(_, on)| **on).map(|(name, _)| *name).collect();
    days.join(",")
}

/// `None` for a field that means other days in each week of a month.
fn new_week(field: &str) -> Option<Week> {
    if field.contains('#') || field.to_ascii_uppercase().replace("JUL", "").contains('L') {
        return None;
    }
    let daily = Cron::from_str(&format!("0 0 * * {field}")).ok()?;
    let mut week = Week::default();
    for (day, on) in week.iter_mut().enumerate() {
        *on = daily.is_time_matching(&(MONDAY + Days::new(day as u64))).ok()?;
    }
    Some(week)
}

/// `None` for a field that was refused.
fn old_week(field: &str) -> Option<Week> {
    let mut week = Week::default();
    for part in field.split(',') {
        let (first, last, step) = old_range(part)?;
        for day in (first..=last).step_by(step) {
            week[day] = true;
        }
    }
    Some(week)
}

/// First day, last day and step of one list entry, Monday = 0.
fn old_range(part: &str) -> Option<(usize, usize, usize)> {
    if part.starts_with(|c: char| c.is_ascii_alphabetic()) {
        return named_range(part);
    }
    let (range, step) = match part.split_once('/') {
        Some((range, step)) => (range, Some(number(step)?)),
        None => (part, None),
    };
    let (first, last, span) = if range == "*" {
        (0, LAST, LAST)
    } else {
        let (first, last) = match range.split_once('-') {
            Some((first, last)) => (number(first)?, Some(number(last)?)),
            None => (number(range)?, None),
        };
        let end = last.or(step.map(|_| LAST)).unwrap_or(first);
        // `0-0` passed for an open range when the step was checked.
        let span = if end == 0 { LAST } else { end };
        (first, end, span.checked_sub(first)?)
    };
    let fits = first <= last && last <= LAST && step.is_none_or(|step| step > 0 && step <= span);
    fits.then_some((first, last, step.unwrap_or(1)))
}

/// Names worked as they do now, but whatever followed them was ignored.
fn named_range(part: &str) -> Option<(usize, usize, usize)> {
    let word = |text: &str| -> usize { text.find(|c: char| !c.is_ascii_alphabetic()).unwrap_or(text.len()) };
    let day = |name: &str| NAMES.iter().position(|known| known.eq_ignore_ascii_case(name));
    let (first, rest) = part.split_at(word(part));
    let last = rest.strip_prefix('-').map(|rest| &rest[..word(rest)]).filter(|name| !name.is_empty());
    let first = day(first)?;
    let last = last.map_or(Some(first), day)?;
    (first <= last).then_some((first, last, 1))
}

fn number(text: &str) -> Option<usize> {
    text.bytes().all(|b| b.is_ascii_digit()).then(|| text.parse().ok())?
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The expected days were printed by APScheduler 3.
    #[test]
    fn knows_the_days_of_the_old_scheduler() {
        for (field, expected) in [
            ("1-5", "Tue,Wed,Thu,Fri,Sat"),
            ("0", "Mon"),
            ("6", "Sun"),
            ("7", "-"),
            ("0-6", "Mon,Tue,Wed,Thu,Fri,Sat,Sun"),
            ("0,6", "Mon,Sun"),
            ("*/2", "Mon,Wed,Fri,Sun"),
            ("*/3", "Mon,Thu,Sun"),
            ("*/7", "-"),
            ("*/0", "-"),
            ("1-5/2", "Tue,Thu,Sat"),
            ("1/2", "Tue,Thu,Sat"),
            ("5/3", "-"),
            ("0-0/3", "Mon"),
            ("1-3/9", "-"),
            ("0-7", "-"),
            ("5-1", "-"),
            ("01", "Tue"),
            ("mon-fri", "Mon,Tue,Wed,Thu,Fri"),
            ("SAT-SUN", "Sat,Sun"),
            ("fri-mon", "-"),
            ("mon,3", "Mon,Thu"),
            ("mon-5", "Mon"),
            ("1-fri", "-"),
            ("mon-fri/2", "Mon,Tue,Wed,Thu,Fri"),
            ("1-5,sun", "Tue,Wed,Thu,Fri,Sat,Sun"),
            ("?", "-"),
            ("5L", "-"),
            ("1#2", "-"),
        ] {
            assert_eq!(old_week(field).map_or("-".into(), |week| listed(&week)), expected, "{field}");
        }
    }

    #[test]
    fn knows_the_days_of_standard_cron() {
        for (field, expected) in [
            ("1-5", "Mon,Tue,Wed,Thu,Fri"),
            ("0", "Sun"),
            ("7", "Sun"),
            ("*/2", "Tue,Thu,Sat,Sun"),
            ("sat-sun", "Sat,Sun"),
            ("*", "Mon,Tue,Wed,Thu,Fri,Sat,Sun"),
            ("5L", "-"),
            ("1#2", "-"),
        ] {
            assert_eq!(new_week(field).map_or("-".into(), |week| listed(&week)), expected, "{field}");
        }
    }

    #[test]
    fn names_only_what_moved() {
        let of = |expression: &str| notices(expression, &Cron::from_str(expression).unwrap());
        for same in ["0 9 * * *", "0 9 1 * *", "0 9 * * mon-fri", "0 9 * * sat-sun", "0 9 * * 0-6", "0 9 * * SUN"] {
            assert_eq!(of(same), [""; 0], "{same}");
        }
        let moved = of("0 9 * * 1-5");
        assert_eq!(moved.len(), 1);
        for part in ["fired on Tue,Wed,Thu,Fri,Sat,", "now fires on Mon,Tue,Wed,Thu,Fri,", "'tue,wed,thu,fri,sat'"] {
            assert!(moved[0].contains(part), "{moved:?}");
        }
        assert!(of("0 9 * * 7")[0].contains("never fired") && of("0 9 * * 7")[0].ends_with("now fires on Sun"));
        let both = of("0 9 1 * mon");
        assert!(both.len() == 1 && both[0].contains("matching both") && both[0].contains("matching either"));
        assert_eq!(of("0 9 13 * 5").len(), 2);
    }
}
