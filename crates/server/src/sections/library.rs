use std::sync::Arc;

use async_trait::async_trait;
use carrier_auth::settings::{SectionCheck, SettingsSection};
use carrier_core::model::Caller;
use carrier_core::ports::LlmProvider;
use carrier_core::{Error, Result, Value};
use serde::{Deserialize, Serialize};

use super::LlmChoice;

/// The section `library`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LibrarySettings {
    /// Finds scripts for people who describe them; `None`: there is no such
    /// search.
    pub search_llm: Option<LlmChoice>,
}

impl SettingsSection for LibrarySettings {
    const NAME: &'static str = "library";
}

pub struct LibraryCheck(pub Arc<dyn LlmProvider>);

#[async_trait]
impl SectionCheck for LibraryCheck {
    async fn check(&self, _: &Caller, value: &Value) -> Result<()> {
        let settings = LibrarySettings::deserialize(value).map_err(Error::internal)?;
        settings.search_llm.map_or(Ok(()), |choice| choice.check(&*self.0))
    }
}
