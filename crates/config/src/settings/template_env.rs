use std::collections::BTreeMap;

use carrier_core::Value;
use carrier_net::mask::{is_secret_name, masker};

use super::Settings;
use crate::env::Vars;

/// What `TEMPLATE_ENV_ALLOWLIST` comes to.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TemplateEnv {
    /// The variables templates may read, with their values.
    pub allowed: BTreeMap<String, String>,
    /// Listed, but refused as secrets.
    pub refused: Vec<String>,
}

/// By its name, or because its value holds a secret known by another name.
fn is_secret(name: &str, value: &str) -> bool {
    let value = Value::from(value);
    is_secret_name(name) || masker().mask_known(value.clone()) != value
}

impl Settings {
    /// The listed variables that are set, without secrets. A name starting
    /// with `_` cannot be read by a template at all. Call after the secrets of
    /// `vars` were given to the masker.
    pub fn template_env(&self, vars: &Vars) -> TemplateEnv {
        let mut env = TemplateEnv::default();
        let names = self.datasources.template_env_allowlist.iter().map(|name| name.trim());
        for name in names.filter(|name| !name.is_empty() && !name.starts_with('_')) {
            let value = vars.get(name).map(String::as_str);
            if is_secret(name, value.unwrap_or_default()) {
                env.refused.push(name.to_owned());
            } else if let Some(value) = value {
                env.allowed.insert(name.to_owned(), value.to_owned());
            }
        }
        env
    }
}
