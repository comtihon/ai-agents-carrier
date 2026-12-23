use std::sync::Arc;

use carrier_core::model::{Document, Ownership};
use carrier_core::ports::Repository;
use carrier_core::{Error, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// A Python script `python` steps refer to by `script_id`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ScriptDefinition {
    #[serde(alias = "_id")]
    pub id: String,
    pub name: String,
    pub description: Option<String>,
    pub code: String,
    pub created_at: Option<DateTime<Utc>>,
    pub updated_at: Option<DateTime<Utc>>,
    #[serde(flatten)]
    pub ownership: Ownership,
}

impl Document for ScriptDefinition {
    const COLLECTION: &'static str = "script_definitions";
    const KIND: &'static str = "script";

    fn id(&self) -> &str {
        &self.id
    }
}

/// Library id of a name: lower case, everything else collapsed to dashes.
pub fn slugify(name: &str) -> String {
    let lower = name.trim().to_lowercase();
    let words: Vec<&str> =
        lower.split(|c: char| !(c.is_ascii_lowercase() || c.is_ascii_digit())).filter(|w| !w.is_empty()).collect();
    if words.is_empty() {
        "script".into()
    } else {
        words.join("-")
    }
}

/// Scripts shared by workflows.
#[derive(Clone)]
pub struct ScriptLibrary {
    scripts: Arc<dyn Repository<ScriptDefinition>>,
}

impl ScriptLibrary {
    pub fn new(scripts: Arc<dyn Repository<ScriptDefinition>>) -> Self {
        Self { scripts }
    }

    pub async fn find(&self, id: &str) -> Result<Option<ScriptDefinition>> {
        self.scripts.get(id).await
    }

    /// The code a step runs. A `script_id` wins over inline `code`, which is
    /// then only the copy the editor shows.
    pub async fn code(&self, script_id: Option<&str>, inline: Option<&str>) -> Result<String> {
        let Some(id) = script_id else { return Ok(inline.unwrap_or_default().to_owned()) };
        let script = self.find(id).await?;
        script.map(|s| s.code).ok_or_else(|| Error::NotFound(format!("Script '{id}' not found in the library")))
    }

    /// Create or update the script a step's inline code is kept as. `id` comes
    /// from names people choose, so it may already be somebody else's: that
    /// script is refused, not overwritten.
    pub async fn capture(&self, id: &str, name: &str, description: &str, code: &str, owner: &Ownership) -> Result<()> {
        let mut script = ScriptDefinition {
            id: id.to_owned(),
            name: name.to_owned(),
            description: Some(description.to_owned()),
            code: code.to_owned(),
            ownership: owner.clone(),
            ..ScriptDefinition::default()
        };
        let now = Utc::now();
        script.updated_at = Some(now);
        script.created_at = Some(now);
        let Some(existing) = self.find(&script.id).await? else { return self.scripts.insert(&script).await };
        let theirs = existing.ownership.owner_id.as_ref();
        if theirs.is_some() && theirs != script.ownership.owner_id.as_ref() {
            return Err(Error::Forbidden(format!("script '{}' belongs to somebody else", script.id)));
        }
        if existing.code == script.code && existing.name == script.name {
            return Ok(());
        }
        script.created_at = existing.created_at;
        script.ownership = existing.ownership;
        self.scripts.put(&script).await
    }
}
