//! What super admins set for the whole deployment while it runs: one stored
//! document per section, and nothing here knows what a section means.
//!
//! The deployment's own configuration (`carrier-config`) is read once at the
//! start; these are read each time they matter.

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use carrier_core::model::{Caller, Document};
use carrier_core::ports::Repository;
use carrier_core::{json, Error, Object, Result, Value};
use chrono::{DateTime, Utc};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::visibility::require_super_admin;

/// The settings of one area. The type needs
/// `#[serde(default, deny_unknown_fields)]`: a field added later then reads as
/// its default, and a misspelt one is refused.
pub trait SettingsSection: Serialize + DeserializeOwned + Default + Send + Sync + 'static {
    /// In the address of the section, and its id in the database.
    const NAME: &'static str;

    /// Refuse a value that makes no sense, with a text for whoever set it.
    fn check(&self) -> Result<()> {
        Ok(())
    }
}

/// Checks of a section that need more than its value, such as whether the
/// agent it names exists.
#[async_trait]
pub trait SectionCheck: Send + Sync {
    async fn check(&self, caller: &Caller, value: &Value) -> Result<()>;
}

type Complete = fn(Value) -> Result<Value>;

/// A section as the settings API knows it.
#[derive(Clone)]
pub struct SectionEntry {
    name: &'static str,
    /// Reads and checks a value; the answer has every field.
    complete: Complete,
    check: Option<Arc<dyn SectionCheck>>,
}

fn complete<S: SettingsSection>(value: Value) -> Result<Value> {
    let section: S = serde_path_to_error::deserialize(value).map_err(|error| {
        let path = error.path().to_string();
        Error::Invalid(format!("{}.{path}: {}", S::NAME, error.inner()))
    })?;
    section.check()?;
    serde_json::to_value(section).map_err(Error::internal)
}

impl SectionEntry {
    pub fn of<S: SettingsSection>() -> Self {
        Self { name: S::NAME, complete: complete::<S>, check: None }
    }

    #[must_use]
    pub fn checked(self, check: Arc<dyn SectionCheck>) -> Self {
        Self { check: Some(check), ..self }
    }

    pub fn name(&self) -> &'static str {
        self.name
    }
}

/// A section as it is stored.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StoredSection {
    pub id: String,
    #[serde(default)]
    pub value: Object,
    /// Grows with every change.
    #[serde(default)]
    pub version: u64,
    #[serde(default)]
    pub updated_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub updated_by: Option<String>,
}

impl Document for StoredSection {
    const COLLECTION: &'static str = "admin_settings";
    const KIND: &'static str = "settings section";

    fn id(&self) -> &str {
        &self.id
    }
}

/// A section as the API shows it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SectionView {
    pub name: &'static str,
    pub value: Value,
    pub defaults: Value,
    /// 0: never saved.
    pub version: u64,
    pub updated_at: Option<DateTime<Utc>>,
    pub updated_by: Option<String>,
}

/// Reads settings, for whatever they apply to. Nothing is cached: a change
/// holds on every replica at once.
#[derive(Clone)]
pub struct AdminSettings(Arc<dyn Repository<StoredSection>>);

impl AdminSettings {
    pub fn new(repository: Arc<dyn Repository<StoredSection>>) -> Self {
        Self(repository)
    }

    /// The section as set, or its defaults. A field a newer version of carrier
    /// stored, or one that cannot be read, is an error: the settings limit
    /// what people may do, so guessing would open something.
    pub async fn get<S: SettingsSection>(&self) -> Result<S> {
        let Some(stored) = self.0.get(S::NAME).await? else { return Ok(S::default()) };
        serde_json::from_value(Value::Object(stored.value))
            .map_err(|error| Error::Internal(format!("the stored settings '{}' cannot be read: {error}", S::NAME)))
    }
}

/// The settings administration, for super admins.
pub struct SettingsDesk {
    stored: Arc<dyn Repository<StoredSection>>,
    sections: BTreeMap<&'static str, SectionEntry>,
}

const ACTION: &str = "see or change the settings";
const WRITE_ATTEMPTS: usize = 10;

fn unknown(name: &str) -> Error {
    Error::NotFound(format!("There are no settings '{name}'"))
}

fn view(entry: &SectionEntry, stored: Option<StoredSection>) -> Result<SectionView> {
    let defaults = (entry.complete)(json!({}))?;
    let mut value = defaults.clone();
    if let (Value::Object(value), Some(stored)) = (&mut value, &stored) {
        value.extend(stored.value.clone());
    }
    let (version, updated_at, updated_by) = stored.map(|s| (s.version, s.updated_at, s.updated_by)).unwrap_or_default();
    Ok(SectionView { name: entry.name, value, defaults, version, updated_at, updated_by })
}

impl SettingsDesk {
    /// [`Error::Internal`] when two sections have one name.
    pub fn new(
        stored: Arc<dyn Repository<StoredSection>>,
        entries: impl IntoIterator<Item = SectionEntry>,
    ) -> Result<Self> {
        let mut sections = BTreeMap::new();
        for entry in entries {
            let name = entry.name;
            if sections.insert(name, entry).is_some() {
                return Err(Error::Internal(format!("two settings sections are called '{name}'")));
            }
        }
        Ok(Self { stored, sections })
    }

    pub async fn list(&self, caller: &Caller) -> Result<BTreeMap<&'static str, SectionView>> {
        require_super_admin(caller, ACTION)?;
        let mut found = BTreeMap::new();
        for (name, entry) in &self.sections {
            found.insert(*name, view(entry, self.stored.get(name).await?)?);
        }
        Ok(found)
    }

    pub async fn get(&self, caller: &Caller, name: &str) -> Result<SectionView> {
        require_super_admin(caller, ACTION)?;
        let entry = self.sections.get(name).ok_or_else(|| unknown(name))?;
        view(entry, self.stored.get(name).await?)
    }

    /// Change the fields `change` has; `null` sets one back to its default.
    /// `version`: the one the change was made on, refused when outdated.
    pub async fn save(
        &self,
        caller: &Caller,
        name: &str,
        change: &Object,
        version: Option<u64>,
    ) -> Result<SectionView> {
        require_super_admin(caller, ACTION)?;
        let entry = self.sections.get(name).ok_or_else(|| unknown(name))?;
        for _ in 0..WRITE_ATTEMPTS {
            let stored = self.stored.get(name).await?;
            let current = stored.as_ref().map_or(0, |s| s.version);
            if version.is_some_and(|version| version != current) {
                return Err(Error::Conflict(format!(
                    "The settings '{name}' were changed by someone else; load them again and repeat your change"
                )));
            }
            let mut value = stored.as_ref().map(|s| s.value.clone()).unwrap_or_default();
            for (field, new) in change {
                if new.is_null() {
                    value.shift_remove(field);
                } else {
                    value.insert(field.clone(), new.clone());
                }
            }
            let Value::Object(value) = (entry.complete)(value.into())? else {
                return Err(Error::Internal(format!("the settings '{name}' are not an object")));
            };
            if let Some(check) = &entry.check {
                check.check(caller, &Value::Object(value.clone())).await?;
            }
            let subject = caller.subject();
            let next = StoredSection {
                id: name.to_owned(),
                value,
                version: current + 1,
                updated_at: Some(Utc::now()),
                updated_by: subject.map(|s| s.name.clone().or(s.email.clone()).unwrap_or_else(|| s.id.clone())),
            };
            let written = match stored {
                Some(_) => self.stored.replace_if(&next, "version", &json!(current)).await?,
                None => match self.stored.insert(&next).await {
                    Ok(()) => true,
                    Err(Error::Conflict(_)) => false,
                    Err(error) => return Err(error),
                },
            };
            if written {
                return view(entry, Some(next));
            }
        }
        Err(Error::Conflict(format!("the settings '{name}' are being changed by someone else; try again")))
    }
}

#[cfg(test)]
#[path = "settings_tests.rs"]
mod tests;
