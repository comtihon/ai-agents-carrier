use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use carrier_core::ports::{KeyValueStore, Repository, UsageCount, UsageKind, UsageLog, UsageRecord};
use carrier_core::{Error, Object, Result, Value};
use chrono::{DateTime, Datelike, Utc};
use futures::future::{try_join, try_join_all};
use serde::Serialize;
use tokio::sync::OnceCell;

use crate::bucket::{full_hour, midnight, Tier, UsageBucket, UsageMark, UsedKind};
use crate::period::Window;

const RECORDED_SINCE: &str = "recorded_since";
const RUNS_SINCE: &str = "runs_since";
const ONCE: &str = "usage:once";
/// As long as Pub/Sub delivers a message again.
const ONCE_FOR: Duration = Duration::from_secs(7 * 24 * 3600);

/// Tokens used; the total is `input + output`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct Tokens {
    /// All input, from the prompt cache or not.
    pub input: u64,
    pub cached_input: u64,
    pub output: u64,
    pub total: u64,
}

impl From<UsageCount> for Tokens {
    fn from(count: UsageCount) -> Self {
        let positive = |n: i64| u64::try_from(n).unwrap_or_default();
        let (input, output) = (positive(count.input_tokens), positive(count.output_tokens));
        Self { input, cached_input: positive(count.cached_input_tokens), output, total: input + output }
    }
}

/// Whose usage to add up.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Spender {
    /// By their id: what they asked in the chat and the runs they started.
    User(String),
    /// What counted for the team at the time.
    Team(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpentOn {
    Chat,
    /// The chat, agents, and carrier's own calls of language models.
    Everything,
}

/// Start of the current UTC day, for a cap per day.
pub fn day_start(now: DateTime<Utc>) -> DateTime<Utc> {
    midnight(now)
}

/// Start of the current UTC month, for a cap per month.
pub fn month_start(now: DateTime<Utc>) -> DateTime<Utc> {
    midnight(now) - chrono::TimeDelta::days(i64::from(now.day0()))
}

/// Counts what is used and adds it up. Shared by all replicas.
pub struct Ledger {
    pub(crate) buckets: Arc<dyn Repository<UsageBucket>>,
    marks: Arc<dyn Repository<UsageMark>>,
    /// What was counted of each run, to count it once.
    pub(crate) values: Arc<dyn KeyValueStore>,
    began: OnceCell<()>,
}

impl Ledger {
    pub fn new(
        buckets: Arc<dyn Repository<UsageBucket>>,
        marks: Arc<dyn Repository<UsageMark>>,
        values: Arc<dyn KeyValueStore>,
    ) -> Self {
        Self { buckets, marks, values, began: OnceCell::new() }
    }

    /// [`UsageLog::record`] that says whether it worked.
    pub async fn add(&self, record: &UsageRecord) -> Result<()> {
        self.began.get_or_try_init(|| self.begin(RECORDED_SINCE, Utc::now())).await?;
        if let Some(name) = &record.once {
            let name = format!("{}:{name}", record.key.kind.as_str());
            if !self.values.set_once(ONCE, &name, Value::Bool(true), Some(ONCE_FOR)).await? {
                return Ok(());
            }
        }
        self.count(record).await?;
        let UsageRecord { at, key, .. } = record;
        let workflow = key.workflow_id.as_ref().filter(|_| key.kind == UsageKind::Run);
        let used = [
            (UsedKind::Agent, key.agent_id.as_ref()),
            (UsedKind::Agent, key.member_id.as_ref()),
            (UsedKind::Script, key.script_id.as_ref()),
            (UsedKind::Workflow, workflow),
        ];
        let marks = used.into_iter().filter_map(|(kind, id)| Some(UsageMark::new(kind, id?, *at)));
        try_join_all(marks.map(|mark| async move { self.marks.put(&mark).await })).await?;
        Ok(())
    }

    /// Only the counters: for something that happened earlier.
    pub(crate) async fn count(&self, record: &UsageRecord) -> Result<()> {
        if record.count.is_zero() {
            return Ok(());
        }
        let (hour, day) = (UsageBucket::of(record, Tier::Hour)?, UsageBucket::of(record, Tier::Day)?);
        let add = |bucket| self.buckets.add(bucket, &UsageCount::FIELDS);
        try_join(add(&hour), add(&day)).await.map(drop)
    }

    /// Remember a moment, once.
    async fn begin(&self, name: &str, at: DateTime<Utc>) -> Result<()> {
        match self.marks.insert(&UsageMark::new(UsedKind::Ledger, name, at)).await {
            Err(Error::Conflict(_)) => Ok(()),
            stored => stored,
        }
    }

    async fn moment(&self, name: &str) -> Result<Option<DateTime<Utc>>> {
        Ok(self.marks.get(&UsageMark::id_of(UsedKind::Ledger, name)).await?.map(|mark| mark.at))
    }

    /// When recording began. Nothing is known of what was used before.
    pub async fn recorded_since(&self) -> Result<Option<DateTime<Utc>>> {
        self.moment(RECORDED_SINCE).await
    }

    /// How far back runs were counted; further than anything else once the
    /// runs of the time before were.
    pub async fn runs_since(&self) -> Result<Option<DateTime<Utc>>> {
        match self.moment(RUNS_SINCE).await? {
            Some(at) => Ok(Some(at)),
            None => self.recorded_since().await,
        }
    }

    pub(crate) async fn is_backfilled(&self) -> Result<bool> {
        Ok(self.moment(RUNS_SINCE).await?.is_some())
    }

    pub(crate) async fn backfilled(&self, since: DateTime<Utc>) -> Result<()> {
        self.begin(RUNS_SINCE, since).await
    }

    /// The last use of everything of a kind that was used since recording
    /// began, by id.
    pub async fn last_used(&self, kind: UsedKind) -> Result<BTreeMap<String, DateTime<Utc>>> {
        let filter = Object::from_iter([("kind".to_owned(), kind.as_str().into())]);
        Ok(self.marks.find(filter).await?.into_iter().map(|mark| (mark.item_id, mark.at)).collect())
    }

    pub async fn last_used_one(&self, kind: UsedKind, id: &str) -> Result<Option<DateTime<Utc>>> {
        Ok(self.marks.get(&UsageMark::id_of(kind, id)).await?.map(|mark| mark.at))
    }

    /// The counters of some kinds in a time.
    pub async fn read(&self, kinds: &[UsageKind], window: &Window) -> Result<Vec<UsageBucket>> {
        let parts = window.parts();
        let reads = parts.iter().flat_map(|part| kinds.iter().map(move |kind| (part, *kind)));
        let found = reads.map(|(part, kind)| async move {
            let slot = part.tier.slot(kind, part.date);
            let mut found = self.buckets.find(Object::from_iter([("slot".to_owned(), slot.into())])).await?;
            found.retain(|bucket| bucket.at >= part.from && bucket.at <= part.to);
            Ok::<_, Error>(found)
        });
        Ok(try_join_all(found).await?.into_iter().flatten().collect())
    }

    async fn spending(&self, on: SpentOn, since: DateTime<Utc>) -> Result<Vec<UsageBucket>> {
        let kinds: &[UsageKind] = match on {
            SpentOn::Chat => &[UsageKind::Chat],
            SpentOn::Everything => &[UsageKind::Chat, UsageKind::Agent, UsageKind::Llm],
        };
        let window = Window { from: full_hour(since), to: Utc::now(), hourly: false };
        self.read(kinds, &window).await
    }

    /// The tokens somebody used since the start of the hour of `since`.
    pub async fn spent(&self, by: &Spender, on: SpentOn, since: DateTime<Utc>) -> Result<Tokens> {
        let mut sum = UsageCount::default();
        for bucket in self.spending(on, since).await? {
            let theirs = match by {
                Spender::User(id) => bucket.key.user_id.as_ref() == Some(id),
                Spender::Team(id) => bucket.key.team_id.as_ref() == Some(id),
            };
            if theirs {
                sum += bucket.count;
            }
        }
        Ok(sum.into())
    }

    /// [`Self::spent`] of everybody who used something.
    pub async fn spent_by_all(&self, on: SpentOn, since: DateTime<Utc>) -> Result<BTreeMap<Spender, Tokens>> {
        let mut sums: BTreeMap<Spender, UsageCount> = BTreeMap::new();
        for bucket in self.spending(on, since).await? {
            let (user, team) = (bucket.key.user_id.map(Spender::User), bucket.key.team_id.map(Spender::Team));
            for spender in user.into_iter().chain(team) {
                *sums.entry(spender).or_default() += bucket.count;
            }
        }
        Ok(sums.into_iter().map(|(spender, sum)| (spender, sum.into())).collect())
    }
}

#[async_trait]
impl UsageLog for Ledger {
    async fn record(&self, usage: UsageRecord) {
        if let Err(error) = self.add(&usage).await {
            tracing::warn!(kind = usage.key.kind.as_str(), %error, "usage could not be counted");
        }
    }
}
