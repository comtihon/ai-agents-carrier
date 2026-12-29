//! Which scripts and agents are cleaned.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use carrier_agents::model::RuntimePool;
use carrier_core::model::{AgentDefinition, Document, Owned, Run};
use carrier_core::ports::Repository;
use carrier_core::{json, Object, Result, Value};
use carrier_steps::scripts::ScriptDefinition;
use chrono::{DateTime, TimeDelta, Utc};
use serde::Serialize;

use super::raw::{RawDataSource, RawDraft, RawIntegration, RawSettings};
use super::records::Kind;
use super::settings::{ItemMode, ItemRule};
use super::Autoclean;
use crate::plugins::apps::ConnectedApp;

/// An item that is in no workflow may have been made for the next one. So it
/// stays this long after it was last changed.
const GRACE: TimeDelta = TimeDelta::days(7);

/// A script or an agent.
pub(super) trait Item: Owned + PartialEq {
    const SORT: Kind;
    fn touched(&self) -> Option<DateTime<Utc>>;
    /// Not carrier's to clean: it comes with carrier, or from git.
    fn is_foreign(&self) -> bool;
    /// What a workflow may call it.
    fn called(&self) -> Vec<&str>;
}

impl Item for ScriptDefinition {
    const SORT: Kind = Kind::Script;
    fn touched(&self) -> Option<DateTime<Utc>> {
        self.updated_at.max(self.created_at)
    }
    fn is_foreign(&self) -> bool {
        self.source.is_some()
    }
    fn called(&self) -> Vec<&str> {
        vec![&self.id]
    }
}

impl Item for AgentDefinition {
    const SORT: Kind = Kind::Agent;
    fn touched(&self) -> Option<DateTime<Utc>> {
        self.updated_at.max(self.created_at)
    }
    fn is_foreign(&self) -> bool {
        self.builtin || self.managed_by.is_some() || self.is_shipped() || self.source.is_some()
    }
    fn called(&self) -> Vec<&str> {
        // A step may ask for a role.
        std::iter::once(&self.id).chain(std::iter::once(&self.name)).chain(&self.roles).map(String::as_str).collect()
    }
}

/// An item that would be, or was, cleaned.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub(super) struct Found<T> {
    #[serde(skip)]
    pub item: T,
    pub id: String,
    pub name: String,
    pub last_used_at: Option<DateTime<Utc>>,
    pub reason: String,
}

#[derive(Debug, Clone)]
pub(super) struct Items<T> {
    pub found: Vec<Found<T>>,
    /// Kept because nobody knows when they were last used.
    pub unknown: usize,
}

/// What an item is judged by.
pub(super) struct Facts {
    pub now: DateTime<Utc>,
    pub last_used: Option<DateTime<Utc>>,
    /// Since when every use is recorded.
    pub recorded_since: Option<DateTime<Utc>>,
    /// Some workflow, pool or connected app names it.
    pub referenced: bool,
    pub touched: Option<DateTime<Utc>>,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Verdict {
    Keep,
    /// It would be decided by its last use, which is unknown.
    Unknown,
    Clean(String),
}

pub(super) fn judge(rule: &ItemRule, facts: &Facts) -> Verdict {
    let (by_use, by_reference) = match rule.mode {
        ItemMode::Disabled => return Verdict::Keep,
        ItemMode::Unused => (true, false),
        ItemMode::Unreferenced => (false, true),
        ItemMode::Both => (true, true),
    };
    let since = facts.now - TimeDelta::days(rule.days.into());
    let changed_after = |moment| facts.touched.is_some_and(|touched| touched > moment);
    if by_reference && (facts.referenced || changed_after(facts.now - GRACE)) {
        return Verdict::Keep;
    }
    if !by_use {
        return Verdict::Clean("in no workflow".into());
    }
    if changed_after(since) {
        return Verdict::Keep;
    }
    let Some(last_used) = facts.last_used else { return Verdict::Unknown };
    if last_used > since {
        return Verdict::Keep;
    }
    // Later uses may have gone unnoticed.
    if facts.recorded_since.is_none_or(|recorded| recorded > since) {
        return Verdict::Unknown;
    }
    let mut reason = format!("not used since {}", last_used.format("%Y-%m-%d"));
    if by_reference {
        reason.push_str(", in no workflow");
    } else if facts.referenced {
        reason.push_str("; a workflow still names it");
    }
    Verdict::Clean(reason)
}

/// Every text in `value`.
fn texts(value: &Value, into: &mut BTreeSet<String>) {
    match value {
        Value::String(text) => {
            into.insert(text.clone());
            // As the name of a role is read.
            into.insert(text.trim().to_lowercase());
        }
        Value::Array(items) => items.iter().for_each(|item| texts(item, into)),
        Value::Object(fields) => fields.values().for_each(|item| texts(item, into)),
        _ => {}
    }
}

/// Everything definitions name. Any text that equals an id counts, whatever
/// field it is in: better to keep one too many.
pub(super) struct References {
    /// By workflows, pools and connected apps.
    stored: BTreeSet<String>,
    /// By what uses items without a workflow, or will. The use of these may
    /// not be recorded, so "unused" does not apply either; nor to what
    /// unfinished runs still work with.
    needed: BTreeSet<String>,
}

impl Autoclean {
    async fn raw<T: Document + Into<Object>>(&self, into: &mut BTreeSet<String>) -> Result<()> {
        let stored: Arc<dyn Repository<T>> = self.store.repository();
        for document in stored.list_all().await? {
            texts(&Value::Object(document.into()), into);
        }
        Ok(())
    }

    pub(super) async fn references(&self, unfinished: &[Run]) -> Result<References> {
        let (mut stored, mut needed) = (BTreeSet::new(), BTreeSet::new());
        let mut workflows = BTreeMap::new();
        for workflow in self.workflows.list_all().await? {
            let mut named = BTreeSet::new();
            texts(&json!([workflow.steps, workflow.on_finish]), &mut named);
            stored.extend(named.iter().cloned());
            workflows.insert(workflow.id, named);
        }
        let pools: Arc<dyn Repository<RuntimePool>> = self.store.repository();
        let mut members: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for pool in pools.list_all().await? {
            let agents: Vec<_> = pool.members.into_iter().map(|member| member.agent_id).collect();
            stored.extend(agents.iter().cloned());
            members.insert(pool.id, agents);
        }
        let apps: Arc<dyn Repository<ConnectedApp>> = self.store.repository();
        texts(&json!(apps.list_all().await?), &mut stored);
        self.raw::<RawDataSource>(&mut needed).await?;
        self.raw::<RawSettings>(&mut needed).await?;
        self.raw::<RawIntegration>(&mut needed).await?;
        self.raw::<RawDraft>(&mut needed).await?;
        for run in unfinished {
            // It may go on with its workflow as that is now.
            needed.insert(run.graph_id.clone());
            // Lists leave the definition out.
            if let Some(run) = self.run_store.get(&run.id).await? {
                texts(&json!([run.workflow_definition, run.dynamic]), &mut needed);
            }
        }
        // A run may start another workflow.
        while let Some(id) = workflows.keys().find(|id| needed.contains(*id)).cloned() {
            needed.extend(workflows.remove(&id).unwrap_or_default());
        }
        // The members of a pool work for the agents that run there, and for
        // the chat when the pool answers in it.
        let agents = self.agents.list_all().await?;
        let working = agents.iter().filter(|agent| agent.called().into_iter().any(|name| needed.contains(name)));
        let mut places: BTreeSet<String> = working.filter_map(|agent| agent.pool_id.clone()).collect();
        places.extend(members.keys().filter(|pool| needed.contains(*pool)).cloned());
        needed.extend(places.iter().filter_map(|pool| members.remove(pool)).flatten());
        Ok(References { stored, needed })
    }

    pub(super) async fn items<T: Item>(
        &self,
        stored: &Arc<dyn Repository<T>>,
        rule: &ItemRule,
        references: &References,
        now: DateTime<Utc>,
    ) -> Result<Items<T>> {
        let mut items = Items { found: Vec::new(), unknown: 0 };
        if rule.mode == ItemMode::Disabled {
            return Ok(items);
        }
        let pins = self.pinned(T::SORT).await?;
        let last_used: BTreeMap<String, DateTime<Utc>> = self.usage.last_used(T::SORT).await?;
        let recorded_since = self.usage.recorded_since().await?;
        for item in stored.list().await? {
            let is_named = |names: &BTreeSet<String>| item.called().into_iter().any(|name| names.contains(name));
            if item.is_foreign() || pins.contains(item.id()) || is_named(&references.needed) {
                continue;
            }
            let last_used = last_used.get(item.id()).copied();
            let (referenced, touched) = (is_named(&references.stored), item.touched());
            let facts = Facts { now, last_used, recorded_since, referenced, touched };
            match judge(rule, &facts) {
                Verdict::Keep => {}
                Verdict::Unknown => items.unknown += 1,
                Verdict::Clean(reason) => items.found.push(Found {
                    id: item.id().to_owned(),
                    name: item.name().to_owned(),
                    last_used_at: last_used,
                    reason,
                    item,
                }),
            }
        }
        Ok(items)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn judged(mode: ItemMode, last_used: Option<i64>, referenced: bool, touched: Option<i64>) -> Verdict {
        let now = DateTime::from_timestamp(1_800_000_000, 0).unwrap();
        let ago = |days| now - TimeDelta::days(days);
        let recorded_since = Some(ago(500));
        let facts = Facts { now, last_used: last_used.map(ago), recorded_since, referenced, touched: touched.map(ago) };
        judge(&ItemRule { mode, days: 30 }, &facts)
    }

    fn cleaned(verdict: &Verdict) -> bool {
        matches!(verdict, Verdict::Clean(_))
    }

    #[test]
    fn unknown_use_is_not_unused() {
        for mode in [ItemMode::Unused, ItemMode::Both] {
            assert_eq!(judged(mode, None, false, Some(400)), Verdict::Unknown);
            assert_eq!(judged(mode, None, false, None), Verdict::Unknown);
        }
    }

    #[test]
    fn nothing_is_unused_before_use_was_recorded_that_long() {
        let now = DateTime::from_timestamp(1_800_000_000, 0).unwrap();
        let ago = |days| now - TimeDelta::days(days);
        for mode in [ItemMode::Unused, ItemMode::Both] {
            let verdict = |recorded_since| {
                let last_used = Some(ago(60));
                let facts = Facts { now, last_used, recorded_since, referenced: false, touched: Some(ago(400)) };
                judge(&ItemRule { mode, days: 30 }, &facts)
            };
            assert_eq!(verdict(None), Verdict::Unknown);
            assert_eq!(verdict(Some(ago(29))), Verdict::Unknown);
            assert!(cleaned(&verdict(Some(ago(30)))));
        }
    }

    #[test]
    fn unused_goes_by_the_last_use() {
        assert!(cleaned(&judged(ItemMode::Unused, Some(31), false, Some(400))));
        assert!(cleaned(&judged(ItemMode::Unused, Some(31), true, Some(400))));
        assert_eq!(judged(ItemMode::Unused, Some(29), false, Some(400)), Verdict::Keep);
        // Somebody works on it.
        assert_eq!(judged(ItemMode::Unused, Some(31), false, Some(2)), Verdict::Keep);
    }

    #[test]
    fn unreferenced_goes_by_the_workflows() {
        assert!(cleaned(&judged(ItemMode::Unreferenced, None, false, Some(8))));
        assert!(cleaned(&judged(ItemMode::Unreferenced, Some(0), false, None)));
        assert_eq!(judged(ItemMode::Unreferenced, None, true, Some(400)), Verdict::Keep);
        // Just made, for a workflow that is not saved yet.
        assert_eq!(judged(ItemMode::Unreferenced, None, false, Some(6)), Verdict::Keep);
    }

    #[test]
    fn both_needs_both() {
        assert!(cleaned(&judged(ItemMode::Both, Some(31), false, Some(400))));
        assert_eq!(judged(ItemMode::Both, Some(31), true, Some(400)), Verdict::Keep);
        assert_eq!(judged(ItemMode::Both, Some(29), false, Some(400)), Verdict::Keep);
        assert_eq!(judged(ItemMode::Disabled, Some(999), false, None), Verdict::Keep);
    }
}
