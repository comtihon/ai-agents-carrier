use carrier_core::ports::LlmProvider;
use carrier_core::{Error, Result};
use serde::{Deserialize, Serialize};

/// A model of one of the providers the deployment configured.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LlmChoice {
    pub provider: String,
    /// Blank or left out: the provider's default.
    #[serde(default)]
    pub model: Option<String>,
}

impl LlmChoice {
    pub fn model(&self) -> Option<String> {
        self.model.as_deref().map(str::trim).filter(|model| !model.is_empty()).map(str::to_owned)
    }

    /// Whether carrier can ask it.
    pub fn check(&self, llms: &dyn LlmProvider) -> Result<()> {
        let names = llms.names();
        if names.iter().any(|name| name.eq_ignore_ascii_case(self.provider.trim())) {
            return Ok(());
        }
        let known = if names.is_empty() { "none is configured".into() } else { format!("one of {}", names.join(", ")) };
        Err(Error::Invalid(format!("There is no LLM provider '{}' ({known})", self.provider)))
    }
}
