use serde::{Deserialize, Serialize};

use carrier_core::{Error, Result};

/// Where a secret comes from, besides being stored as entered.
///
/// All of it is resolved for one request inside the backend. `bound_host` is
/// set by the backend on save and never taken from a caller: it is what keeps
/// an edited `base_url` from sending the secret to somebody else's server.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SecretRefs {
    /// Name of a backend configuration key.
    pub from_config: Option<String>,
    /// A Secret Manager reference, `<secret>[#prop][@version]`.
    pub secret_ref: Option<String>,
    /// `kms1:<base64>`: a typed secret sealed on save.
    pub secret_enc: Option<String>,
    pub bound_host: Option<String>,
}

impl SecretRefs {
    /// Whether any reference stands in for a literal secret.
    pub fn is_set(&self) -> bool {
        [&self.from_config, &self.secret_ref, &self.secret_enc]
            .into_iter()
            .any(|r| r.as_deref().is_some_and(|r| !r.is_empty()))
    }
}

/// How requests of a data source authenticate.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum DataSourceAuth {
    #[default]
    None,
    Bearer {
        #[serde(default)]
        token: String,
        #[serde(flatten)]
        refs: SecretRefs,
    },
    Basic {
        username: String,
        #[serde(default)]
        password: String,
        #[serde(flatten)]
        refs: SecretRefs,
    },
    Header {
        header_name: String,
        #[serde(default)]
        value: String,
        #[serde(flatten)]
        refs: SecretRefs,
    },
    /// The secret is a query-string argument, for APIs that take a key nowhere
    /// else. Every URL in an error or a log has it removed.
    Query {
        param_name: String,
        #[serde(default)]
        value: String,
        #[serde(flatten)]
        refs: SecretRefs,
    },
    /// A token minted by one of the backend's own OAuth2 identities; `None` is
    /// the deployment's default one.
    ServiceIdentity {
        #[serde(default)]
        identity: Option<String>,
    },
    /// A Google Workspace token minted by impersonating the configured service
    /// account. `impersonate_subject` may only repeat that account: free
    /// choice would lend the caller any account the backend can impersonate.
    Google {
        #[serde(default)]
        impersonate_subject: Option<String>,
        #[serde(default)]
        scopes: Vec<String>,
    },
}

/// The secret of an auth block, whatever the block calls it.
#[derive(Debug, Clone, Copy)]
pub struct SecretSlot<'a> {
    /// Wire name of the field: `token`, `password` or `value`.
    pub field: &'static str,
    pub value: &'a str,
    pub refs: &'a SecretRefs,
}

fn is_param_name(name: &str) -> bool {
    (1..=128).contains(&name.len()) && name.bytes().all(|b| b.is_ascii_alphanumeric() || b"_.-[]".contains(&b))
}

impl DataSourceAuth {
    /// Wire name of the variant.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Bearer { .. } => "bearer",
            Self::Basic { .. } => "basic",
            Self::Header { .. } => "header",
            Self::Query { .. } => "query",
            Self::ServiceIdentity { .. } => "service_identity",
            Self::Google { .. } => "google",
        }
    }

    /// The secret the block carries; `None` for blocks without one.
    pub fn secret(&self) -> Option<SecretSlot<'_>> {
        let (field, value, refs) = match self {
            Self::Bearer { token, refs } => ("token", token, refs),
            Self::Basic { password, refs, .. } => ("password", password, refs),
            Self::Header { value, refs, .. } | Self::Query { value, refs, .. } => ("value", value, refs),
            Self::None | Self::ServiceIdentity { .. } | Self::Google { .. } => return None,
        };
        Some(SecretSlot { field, value, refs })
    }

    /// Whether `other` sends a secret the same way: same type, and the same
    /// user, header or argument name.
    pub fn sends_like(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Basic { username: a, .. }, Self::Basic { username: b, .. })
            | (Self::Header { header_name: a, .. }, Self::Header { header_name: b, .. })
            | (Self::Query { param_name: a, .. }, Self::Query { param_name: b, .. }) => a == b,
            _ => self.kind() == other.kind(),
        }
    }

    /// Mutable access to the secret value and its references.
    pub fn secret_mut(&mut self) -> Option<(&mut String, &mut SecretRefs)> {
        match self {
            Self::Bearer { token: value, refs }
            | Self::Basic { password: value, refs, .. }
            | Self::Header { value, refs, .. }
            | Self::Query { value, refs, .. } => Some((value, refs)),
            Self::None | Self::ServiceIdentity { .. } | Self::Google { .. } => None,
        }
    }

    /// Refuse a block that has no secret to send.
    pub fn validate(&self) -> Result<()> {
        if let Some(slot) = self.secret() {
            if slot.value.is_empty() && !slot.refs.is_set() {
                return Err(Error::Invalid(format!(
                    "auth.{} is required (or auth.from_config / auth.secret_ref)",
                    slot.field
                )));
            }
        }
        match self {
            Self::Query { param_name, .. } if !is_param_name(param_name) => Err(Error::Invalid(format!(
                "auth.param_name '{param_name}' is not a usable query argument name (1-128 of A-Z a-z 0-9 _ . - [ ])"
            ))),
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use carrier_core::json;

    use super::*;

    #[test]
    fn keeps_the_stored_form() {
        let stored = json!({
            "type": "query", "param_name": "key", "value": "sk-unit-test", "from_config": null, "secret_ref": null,
            "secret_enc": null, "bound_host": "maps.example",
        });
        let auth: DataSourceAuth = serde_json::from_value(stored.clone()).unwrap();
        assert_eq!(serde_json::to_value(&auth).unwrap(), stored);
        assert_eq!(auth.kind(), "query");
        assert_eq!(serde_json::to_value(DataSourceAuth::None).unwrap(), json!({"type": "none"}));
    }

    #[test]
    fn a_secret_block_needs_a_secret() {
        let parse = |v| serde_json::from_value::<DataSourceAuth>(v).unwrap().validate();
        let error = parse(json!({"type": "bearer"})).unwrap_err().to_string();
        assert_eq!(error, "auth.token is required (or auth.from_config / auth.secret_ref)");
        assert!(parse(json!({"type": "bearer", "from_config": "CRM_TOKEN"})).is_ok());
        assert!(parse(json!({"type": "query", "param_name": "a b", "value": "x"})).is_err());
        assert!(parse(json!({"type": "google"})).is_ok());
    }
}
