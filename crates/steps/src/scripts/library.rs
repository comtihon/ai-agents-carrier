use std::sync::Arc;

use async_trait::async_trait;
use carrier_core::model::{Document, ItemSource, Owned, Ownership, ResourceKind};
use carrier_core::ports::{InlineScript, Repository, ScriptCapture};
use carrier_core::{json, Error, Result};
use carrier_datasources::service::ScriptShelf;
use carrier_datasources::LibraryScript;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// Saves of one script that may get in each other's way before giving up.
const SAVE_ATTEMPTS: usize = 4;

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
    /// The definition repository it is synced with.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<ItemSource>,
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

impl Owned for ScriptDefinition {
    const RESOURCE: ResourceKind = ResourceKind::Script;

    fn ownership(&self) -> &Ownership {
        &self.ownership
    }

    fn ownership_mut(&mut self) -> &mut Ownership {
        &mut self.ownership
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn stamp(&mut self, stored: Option<&Self>, now: DateTime<Utc>) {
        self.created_at = stored.and_then(|s| s.created_at).or(Some(now));
        self.updated_at = Some(now);
    }

    fn keep_origin(&mut self, stored: Option<&Self>, written_back: bool) {
        if !written_back {
            self.source = stored.and_then(|s| s.source.clone());
        }
    }
}

/// The mode of a repository whose items are edited in carrier as well, without
/// asking it first.
const TWO_WAY: &str = "both";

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

    /// Create the script, or replace the one with its id, whose owner,
    /// visibility and creation date stay. `may_replace` refuses to; it is asked
    /// about the script that is then replaced, whatever else happens to it
    /// meanwhile.
    async fn save(
        &self,
        mut script: ScriptDefinition,
        may_replace: impl Fn(&Ownership) -> bool + Send + Sync,
    ) -> Result<()> {
        for _ in 0..SAVE_ATTEMPTS {
            let now = Utc::now();
            let Some(stored) = self.find(&script.id).await? else {
                script.stamp(None, now);
                match self.scripts.insert(&script).await {
                    Err(Error::Conflict(_)) => continue,
                    result => return result,
                }
            };
            if !may_replace(&stored.ownership) {
                return Err(Error::Forbidden(format!("script '{}' belongs to somebody else", script.id)));
            }
            let content = |s: &ScriptDefinition| (s.code.clone(), s.name.clone(), s.description.clone());
            if content(&stored) == content(&script) {
                return Ok(());
            }
            if let Some(source) = stored.source.as_ref().filter(|source| source.mode != TWO_WAY) {
                return Err(Error::Forbidden(format!(
                    "script '{}' is managed by repository '{}'",
                    script.id, source.repo_name
                )));
            }
            script.stamp(Some(&stored), now);
            let owner = json!(stored.ownership.owner_id);
            script.ownership = stored.ownership;
            script.source = stored.source;
            if self.scripts.replace_if(&script, "owner_id", &owner).await? {
                return Ok(());
            }
        }
        Err(Error::Conflict(format!("script '{}' is being changed by others; save again", script.id)))
    }
}

#[async_trait]
impl ScriptCapture for ScriptLibrary {
    /// The id comes from names people choose, so it may already be somebody
    /// else's: that script is refused, not overwritten. One without an owner
    /// is everybody's.
    async fn capture(&self, script: InlineScript<'_>) -> Result<String> {
        let id = slugify(script.key);
        let owner = script.owner.owner_id.as_ref();
        let definition = ScriptDefinition {
            id: id.clone(),
            name: script.name.to_owned(),
            description: Some(script.description.to_owned()),
            code: script.code.to_owned(),
            ownership: script.owner.clone(),
            ..ScriptDefinition::default()
        };
        self.save(definition, |theirs| theirs.owner_id.is_none() || theirs.owner_id.as_ref() == owner).await?;
        Ok(id)
    }
}

/// Scripts carrier publishes belong to nobody.
#[async_trait]
impl ScriptShelf for ScriptLibrary {
    async fn put(&self, script: LibraryScript) -> Result<()> {
        let definition = ScriptDefinition {
            id: script.id.to_owned(),
            name: script.name.to_owned(),
            description: Some(script.description.to_owned()),
            code: script.code,
            ..ScriptDefinition::default()
        };
        self.save(definition, |theirs| theirs.owner_id.is_none()).await
    }
}
