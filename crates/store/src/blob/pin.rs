//! When a pinned object may be deleted, and how the pin is written down.

use std::time::Duration;

use chrono::{DateTime, SecondsFormat, Utc};

/// Why an old object is kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Pin {
    Until(DateTime<Utc>),
    /// The mark of a carrier version that decides at each sweep how long a
    /// pinned object is kept.
    Open,
}

impl Pin {
    /// Any mark pins; only one that is a point in time says for how long.
    pub fn parse(mark: &str) -> Self {
        DateTime::parse_from_rfc3339(mark.trim()).map_or(Self::Open, |until| Self::Until(until.to_utc()))
    }

    /// The mark of a pin until `until`; `None` when that has passed.
    pub fn mark(until: DateTime<Utc>) -> Option<String> {
        (until > Utc::now()).then(|| until.to_rfc3339_opts(SecondsFormat::Micros, true))
    }
}

/// Whether the pin of an object last written at `modified` still holds.
/// `open_for`: how long after that an [`Pin::Open`] one does; `None` = for ever.
pub(super) fn holds(pin: Option<Pin>, modified: DateTime<Utc>, open_for: Option<Duration>) -> bool {
    let now = Utc::now();
    match pin {
        None => false,
        Some(Pin::Until(until)) => until > now,
        Some(Pin::Open) => open_for.is_none_or(|window| {
            let window = chrono::Duration::from_std(window).ok();
            window.and_then(|window| modified.checked_add_signed(window)).is_none_or(|end| end > now)
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pin_holds_until_its_end() {
        let now = Utc::now();
        let hour = chrono::Duration::hours(1);
        let window = |hours: u64| Some(Duration::from_secs(hours * 3600));
        for (pin, open_for, expected) in [
            (None, None, false),
            (Some(Pin::Until(now + hour)), window(0), true),
            (Some(Pin::Until(now - hour)), None, false),
            (Some(Pin::Open), None, true),
            (Some(Pin::Open), window(3), true),
            (Some(Pin::Open), window(1), false),
            (Some(Pin::Open), Some(Duration::MAX), true),
        ] {
            assert_eq!(holds(pin, now - hour * 2, open_for), expected, "{pin:?} {open_for:?}");
        }
    }

    #[test]
    fn marks_of_every_version_are_read() {
        let until = Utc::now() + chrono::Duration::hours(1);
        let Pin::Until(read) = Pin::parse(&Pin::mark(until).unwrap()) else { panic!("no end") };
        assert!((read - until).abs() < chrono::Duration::milliseconds(1));
        assert_eq!(Pin::mark(Utc::now()), None);
        // An empty file on disk, the time of pinning in object metadata.
        assert_eq!((Pin::parse(""), Pin::parse("1760000000")), (Pin::Open, Pin::Open));
    }
}
