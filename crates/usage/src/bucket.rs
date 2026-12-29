use carrier_core::model::Document;
use carrier_core::ports::{UsageCount, UsageKey, UsageKind, UsageRecord};
use carrier_core::{Error, Result};
use chrono::{DateTime, DurationRound, NaiveDate, NaiveTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize};

/// How fine a counter is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Tier {
    Hour,
    Day,
}

/// Start of the UTC day of `at`.
pub(crate) fn midnight(at: DateTime<Utc>) -> DateTime<Utc> {
    at.date_naive().and_time(NaiveTime::MIN).and_utc()
}

/// Start of the hour of `at`.
pub(crate) fn full_hour(at: DateTime<Utc>) -> DateTime<Utc> {
    at.duration_trunc(TimeDelta::hours(1)).unwrap_or(at)
}

impl Tier {
    fn start(self, at: DateTime<Utc>) -> DateTime<Utc> {
        match self {
            Self::Hour => full_hour(at),
            Self::Day => midnight(at),
        }
    }

    /// What is read at once: the hours of a day, the days of a month.
    pub fn slot(self, kind: UsageKind, date: NaiveDate) -> String {
        match self {
            Self::Hour => format!("hour:{}:{}", date.format("%Y-%m-%d"), kind.as_str()),
            Self::Day => format!("day:{}:{}", date.format("%Y-%m"), kind.as_str()),
        }
    }
}

/// Everything of one [`UsageKey`] in one hour or on one day.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsageBucket {
    pub id: String,
    pub slot: String,
    /// Start of the hour or day.
    pub at: DateTime<Utc>,
    #[serde(flatten)]
    pub key: UsageKey,
    #[serde(flatten)]
    pub count: UsageCount,
}

impl UsageBucket {
    pub(crate) fn of(record: &UsageRecord, tier: Tier) -> Result<Self> {
        let at = tier.start(record.at);
        let slot = tier.slot(record.key.kind, at.date_naive());
        // Unambiguous whatever the ids contain.
        let key = serde_json::to_string(&record.key).map_err(Error::internal)?;
        let id = format!("{}:{}:{key}", if tier == Tier::Hour { "hour" } else { "day" }, at.format("%Y-%m-%dT%H"));
        Ok(Self { id, slot, at, key: record.key.clone(), count: record.count })
    }
}

impl Document for UsageBucket {
    const COLLECTION: &'static str = "usage_buckets";
    const KIND: &'static str = "usage counter";
    fn id(&self) -> &str {
        &self.id
    }
}

/// Things whose last use is remembered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UsedKind {
    Agent,
    Script,
    Workflow,
    /// Not a use: a moment in the life of the ledger itself.
    Ledger,
}

impl UsedKind {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Agent => "agent",
            Self::Script => "script",
            Self::Workflow => "workflow",
            Self::Ledger => "ledger",
        }
    }
}

/// When something was last used. Never expires.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsageMark {
    pub id: String,
    pub kind: UsedKind,
    pub item_id: String,
    pub at: DateTime<Utc>,
}

impl UsageMark {
    pub(crate) fn new(kind: UsedKind, item: &str, at: DateTime<Utc>) -> Self {
        Self { id: Self::id_of(kind, item), kind, item_id: item.to_owned(), at }
    }

    pub(crate) fn id_of(kind: UsedKind, item: &str) -> String {
        format!("{}:{item}", kind.as_str())
    }
}

impl Document for UsageMark {
    const COLLECTION: &'static str = "usage_marks";
    const KIND: &'static str = "time of last use";
    fn id(&self) -> &str {
        &self.id
    }
}
