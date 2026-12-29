//! What a caller may know of the usage they ask about.

use std::collections::BTreeMap;

use carrier_auth::access::{Catalog, Resource};
use carrier_auth::visibility::{can_see, require_super_admin};
use carrier_core::model::{Caller, ResourceKind};
use carrier_core::ports::{UsageCount, UsageKey, UsageKind};
use carrier_core::{json, Object, Result, Value};
use chrono::{DateTime, Utc};

use crate::bucket::UsageBucket;
use crate::period::{Period, Window};
use crate::Ledger;

/// What every statistic is asked with.
#[derive(Debug, Clone, Copy)]
pub struct Question {
    pub period: Period,
    /// Carrier's own workflows and agents too. Only super admins get them.
    pub include_system: bool,
}

/// Whether an item is carrier's own.
fn is_system(item: &Resource) -> bool {
    item.builtin || item.integration.is_some()
}

/// How a statistic names an item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Named {
    pub name: Option<String>,
    pub deleted: bool,
}

/// All items of one kind, and which of them the caller may know of.
pub(crate) struct Known {
    items: BTreeMap<String, (Resource, bool)>,
    /// They may know what is gone.
    shows_deleted: bool,
}

impl Known {
    pub fn visible(&self) -> impl Iterator<Item = &Resource> {
        self.items.values().filter(|(_, visible)| *visible).map(|(item, _)| item)
    }

    /// Those that exist and are not shown. Carrier's own do not count: they are
    /// nobody's business, or the caller left them out.
    pub fn hidden(&self) -> impl Iterator<Item = &Resource> {
        self.items.values().filter(|(item, visible)| !visible && !is_system(item)).map(|(item, _)| item)
    }

    pub fn exists(&self, id: &str) -> bool {
        self.items.contains_key(id)
    }

    /// `None`: not to be named to the caller.
    pub fn name(&self, id: &str) -> Option<Named> {
        match self.items.get(id) {
            Some((item, true)) => Some(Named { name: Some(display_name(item)), deleted: false }),
            Some(_) => None,
            None => self.shows_deleted.then_some(Named { name: None, deleted: true }),
        }
    }
}

pub(crate) fn display_name(item: &Resource) -> String {
    if item.name.is_empty() { &item.id } else { &item.name }.clone()
}

/// One question of one caller.
pub(crate) struct Scene<'a> {
    pub caller: &'a Caller,
    pub is_super_admin: bool,
    pub include_system: bool,
    pub period: Period,
    pub window: Window,
    pub recorded_since: Option<DateTime<Utc>>,
    pub workflows: Known,
    ledger: &'a Ledger,
    catalog: &'a Catalog,
}

impl<'a> Scene<'a> {
    pub async fn new(ledger: &'a Ledger, catalog: &'a Catalog, caller: &'a Caller, asked: Question) -> Result<Self> {
        let is_super_admin = require_super_admin(caller, "").is_ok();
        let include_system = is_super_admin && asked.include_system;
        let nothing = Known { items: BTreeMap::new(), shows_deleted: false };
        let mut scene = Self {
            caller,
            is_super_admin,
            include_system,
            period: asked.period,
            window: asked.period.until(Utc::now()),
            recorded_since: ledger.recorded_since().await?,
            workflows: nothing,
            ledger,
            catalog,
        };
        scene.workflows = scene.known(ResourceKind::Workflow).await?;
        Ok(scene)
    }

    pub async fn known(&self, kind: ResourceKind) -> Result<Known> {
        let items = self.catalog.list(kind).await?.into_iter().map(|item| {
            let visible = can_see(self.caller, item.standing()) && (self.include_system || !is_system(&item));
            (item.id.clone(), (item, visible))
        });
        Ok(Known { items: items.collect(), shows_deleted: self.is_super_admin })
    }

    /// Counters of the period that belong to a workflow the caller may see, or
    /// to none.
    pub async fn read(&self, kinds: &[UsageKind]) -> Result<Vec<UsageBucket>> {
        self.read_in(kinds, &self.window).await
    }

    pub async fn read_in(&self, kinds: &[UsageKind], window: &Window) -> Result<Vec<UsageBucket>> {
        let mut found = self.ledger.read(kinds, window).await?;
        found.retain(|bucket| bucket.key.workflow_id.as_ref().is_none_or(|id| self.workflows.name(id).is_some()));
        Ok(found)
    }

    /// What every answer begins with.
    pub fn head(&self) -> Object {
        let head = json!({
            "period": self.period,
            "from": self.window.from,
            "to": self.window.to,
            "include_system": self.include_system,
            "recorded_since": self.recorded_since,
        });
        head.as_object().cloned().unwrap_or_default()
    }

    /// The head and the fields of `body`.
    pub fn answer(&self, body: Value) -> Object {
        let mut answer = self.head();
        if let Value::Object(fields) = body {
            answer.extend(fields);
        }
        answer
    }
}

/// Add up `buckets` by what `key` makes of them; `None` leaves one out.
pub(crate) fn sum_by<'b, K: Ord>(
    buckets: impl IntoIterator<Item = &'b UsageBucket>,
    key: impl Fn(&'b UsageKey) -> Option<K>,
) -> BTreeMap<K, UsageCount> {
    let mut sums = BTreeMap::new();
    for bucket in buckets {
        if let Some(key) = key(&bucket.key) {
            *sums.entry(key).or_insert_with(UsageCount::default) += bucket.count;
        }
    }
    sums
}

pub(crate) fn total<'b>(buckets: impl IntoIterator<Item = &'b UsageBucket>) -> UsageCount {
    let mut sum = UsageCount::default();
    buckets.into_iter().for_each(|bucket| sum += bucket.count);
    sum
}

/// The rows of `(rank, id, row)`, highest first. The order of ties does not
/// change between answers.
pub(crate) fn ranked(mut rows: Vec<(i64, String, Value)>, max: usize) -> Vec<Value> {
    rows.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    rows.into_iter().take(max).map(|(_, _, row)| row).collect()
}

pub(crate) fn tokens_of(count: &UsageCount) -> i64 {
    count.input_tokens + count.output_tokens
}
