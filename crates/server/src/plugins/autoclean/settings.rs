//! What is cleaned, as administrators choose it. Everything is off at first.

use std::sync::Arc;

use carrier_core::ports::KeyValueStore;
use carrier_core::{json, Error, Result};
use chrono::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize};

const MAX_DAYS: u32 = 3650;

/// Which scripts, or agents, are cleaned.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ItemMode {
    #[default]
    Disabled,
    /// Not used for some days.
    Unused,
    /// In no workflow.
    Unreferenced,
    /// Both of these.
    Both,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ItemRule {
    pub mode: ItemMode,
    /// How long "unused" is.
    pub days: u32,
}

impl Default for ItemRule {
    fn default() -> Self {
        Self { mode: ItemMode::Disabled, days: 90 }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Combine {
    /// A run goes when every condition holds.
    #[default]
    And,
    /// A run goes when one of them holds.
    Or,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Unit {
    Hours,
    Days,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Age {
    pub value: u32,
    pub unit: Unit,
}

impl Age {
    /// Runs that ended before this moment are older.
    pub fn before(self, now: DateTime<Utc>) -> DateTime<Utc> {
        now - match self.unit {
            Unit::Hours => TimeDelta::hours(self.value.into()),
            Unit::Days => TimeDelta::days(self.value.into()),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RunRule {
    pub enabled: bool,
    pub combine: Combine,
    /// Per workflow. The newest ones are never deleted, whatever else holds;
    /// being beyond them is a condition.
    pub keep_latest: Option<u32>,
    pub successful: bool,
    pub failed: bool,
    pub older_than: Option<Age>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AutocleanSettings {
    pub scripts: ItemRule,
    pub agents: ItemRule,
    pub runs: RunRule,
}

impl AutocleanSettings {
    /// Refuse what cannot be meant.
    pub fn check(&self) -> Result<()> {
        let invalid = |why: &str| Err(Error::Invalid(why.into()));
        for (what, rule) in [("scripts", &self.scripts), ("agents", &self.agents)] {
            if !(1..=MAX_DAYS).contains(&rule.days) {
                return Err(Error::Invalid(format!("{what}: days must be between 1 and {MAX_DAYS}")));
            }
        }
        let runs = &self.runs;
        if runs.keep_latest == Some(0) {
            return invalid("runs: keep at least the latest run, or leave the number out");
        }
        if let Some(age) = runs.older_than {
            let longest = if age.unit == Unit::Days { MAX_DAYS } else { MAX_DAYS * 24 };
            if !(1..=longest).contains(&age.value) {
                return invalid("runs: the age must be at least 1 and at most ten years");
            }
        }
        if runs.successful && runs.failed && runs.combine == Combine::And {
            return invalid("runs: no run is both successful and failed; combine the conditions with OR");
        }
        let any = runs.keep_latest.is_some() || runs.successful || runs.failed || runs.older_than.is_some();
        if runs.enabled && !any {
            return invalid("runs: choose at least one condition");
        }
        Ok(())
    }
}

/// Where the settings are kept.
pub(super) struct SettingsStore(pub Arc<dyn KeyValueStore>);

const NAMESPACE: &str = "autoclean";
const KEY: &str = "settings";

impl SettingsStore {
    /// Settings that cannot be read are an error: nothing is deleted then.
    pub async fn get(&self) -> Result<AutocleanSettings> {
        match self.0.get(NAMESPACE, KEY).await? {
            None => Ok(AutocleanSettings::default()),
            Some(stored) => serde_json::from_value(stored)
                .map_err(|error| Error::Internal(format!("the autoclean settings cannot be read: {error}"))),
        }
    }

    pub async fn put(&self, settings: &AutocleanSettings) -> Result<()> {
        settings.check()?;
        self.0.set(NAMESPACE, KEY, json!(settings), None).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn runs(rule: carrier_core::Value) -> Result<()> {
        let settings: AutocleanSettings = serde_json::from_value(json!({ "runs": rule })).unwrap();
        settings.check()
    }

    #[test]
    fn nothing_is_cleaned_by_default() {
        let settings = AutocleanSettings::default();
        assert_eq!((settings.scripts.mode, settings.agents.mode), (ItemMode::Disabled, ItemMode::Disabled));
        assert!(!settings.runs.enabled);
        settings.check().unwrap();
    }

    #[test]
    fn refuses_rules_that_make_no_sense() {
        for wrong in [
            json!({"enabled": true}),
            json!({"enabled": true, "keep_latest": 0}),
            json!({"enabled": true, "successful": true, "failed": true}),
            json!({"enabled": true, "older_than": {"value": 0, "unit": "days"}}),
        ] {
            assert!(runs(wrong.clone()).is_err(), "{wrong}");
        }
        runs(json!({"enabled": true, "successful": true, "failed": true, "combine": "or"})).unwrap();
        runs(json!({"enabled": true, "keep_latest": 1})).unwrap();
        let days = json!({"scripts": {"mode": "unused", "days": 0}});
        assert!(serde_json::from_value::<AutocleanSettings>(days).unwrap().check().is_err());
        assert!(serde_json::from_value::<AutocleanSettings>(json!({"scrpts": {}})).is_err());
    }
}
