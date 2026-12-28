use std::sync::Arc;

use carrier_core::model::Document;
use carrier_core::ports::Repository;
use carrier_core::{json, Error, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

const ID: &str = "login_script";

/// The login script a super admin stored.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StoredLoginScript {
    pub id: String,
    /// `None`: disabled.
    #[serde(default)]
    pub script: Option<String>,
    /// Only ever grows, also when the script is disabled.
    #[serde(default)]
    pub version: u64,
    #[serde(default)]
    pub updated_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub updated_by: Option<String>,
}

impl Document for StoredLoginScript {
    const COLLECTION: &'static str = "auth_settings";
    const KIND: &'static str = "login script";

    fn id(&self) -> &str {
        &self.id
    }
}

/// Reads and replaces [`StoredLoginScript`].
#[derive(Clone)]
pub struct LoginScriptStore(Arc<dyn Repository<StoredLoginScript>>);

impl LoginScriptStore {
    pub fn new(repository: Arc<dyn Repository<StoredLoginScript>>) -> Self {
        Self(repository)
    }

    pub async fn get(&self) -> Result<Option<StoredLoginScript>> {
        self.0.get(ID).await
    }

    /// Store `script` (`None`: disable) as the next version.
    pub async fn save(&self, script: Option<String>, updated_by: Option<String>) -> Result<StoredLoginScript> {
        for _ in 0..10 {
            let stored = self.get().await?;
            let version = stored.as_ref().map(|s| s.version);
            let next = StoredLoginScript {
                id: ID.into(),
                script: script.clone(),
                version: version.unwrap_or(0) + 1,
                updated_at: Some(Utc::now()),
                updated_by: updated_by.clone(),
            };
            let written = match version {
                Some(version) => self.0.replace_if(&next, "version", &json!(version)).await?,
                None => match self.0.insert(&next).await {
                    Ok(()) => true,
                    Err(Error::Conflict(_)) => false,
                    Err(error) => return Err(error),
                },
            };
            if written {
                return Ok(next);
            }
        }
        Err(Error::Conflict("the login script is being changed by someone else; try again".into()))
    }
}
