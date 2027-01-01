use carrier_auth::settings::SettingsSection;
use carrier_core::{Error, Result};
use serde::{Deserialize, Serialize};

pub const ROLE_CHARS: usize = 64;

/// The section `agents`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AgentSettings {
    /// The roles an agent may be given.
    pub roles: Vec<String>,
}

impl Default for AgentSettings {
    fn default() -> Self {
        Self { roles: ["coder", "reviewer", "validator", "bug-spotter", "researcher"].map(str::to_owned).into() }
    }
}

impl SettingsSection for AgentSettings {
    const NAME: &'static str = "agents";

    fn check(&self) -> Result<()> {
        if clean(&self.roles) != self.roles {
            return Err(Error::Invalid("roles: write each once, in lower case and without spaces around it".into()));
        }
        match self.roles.iter().find(|role| role.chars().count() > ROLE_CHARS) {
            Some(role) => Err(Error::Invalid(format!("roles: '{role}' is longer than {ROLE_CHARS} characters"))),
            None => Ok(()),
        }
    }
}

/// Role names are compared exactly, so they are stored in one form.
pub fn clean(roles: &[String]) -> Vec<String> {
    let mut clean: Vec<String> = Vec::new();
    for role in roles.iter().map(|role| role.trim().to_lowercase()) {
        if !role.is_empty() && !clean.contains(&role) {
            clean.push(role);
        }
    }
    clean
}

impl AgentSettings {
    /// `asked` as an agent that has `kept` gets them. It may keep a role that
    /// has left the list since.
    pub fn allowed(&self, asked: &[String], kept: &[String]) -> Result<Vec<String>> {
        let asked = clean(asked);
        match asked.iter().find(|role| !self.roles.contains(role) && !kept.contains(role)) {
            Some(role) => Err(Error::Invalid(format!(
                "unknown role '{role}' (one of {}); a super admin can add it to the list in the settings",
                self.roles.join(", ")
            ))),
            None => Ok(asked),
        }
    }
}
