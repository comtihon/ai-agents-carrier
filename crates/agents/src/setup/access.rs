//! Access levels of MCP servers behind the credential broker.
//!
//! Every layer (the agent's `mcp` add-on, the step's `mcp_access`, a pool
//! entry's) can only narrow the one before it; `null` denies the server.

use std::collections::BTreeMap;

use carrier_core::{Error, Result, Value};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionLevel {
    Read,
    Write,
}

pub type Permissions = BTreeMap<String, PermissionLevel>;

/// The preset an author picked: a hint for the editor, never read here.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccessPreset {
    Full,
    ReadWrite,
    ReadOnly,
    Issues,
    #[default]
    Custom,
}

/// How far one layer narrows a server. An absent field adds no limit.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AccessLimit {
    /// Only on an add-on entry: `false` switches the server off.
    pub enabled: bool,
    pub preset: AccessPreset,
    /// Tool name globs.
    pub tools: Option<Vec<String>>,
    /// GitHub App permissions of the minted installation token.
    pub permissions: Option<Permissions>,
    /// Read-only git clone credentials; also needs `contents` to be readable.
    pub git_read: bool,
}

impl Default for AccessLimit {
    fn default() -> Self {
        Self { enabled: true, preset: AccessPreset::Custom, tools: None, permissions: None, git_read: true }
    }
}

impl AccessLimit {
    fn check(mut self) -> Result<Self> {
        for name in self.permissions.iter().flat_map(BTreeMap::keys) {
            let valid = name.starts_with(|c: char| c.is_ascii_lowercase())
                && name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
            if !valid {
                return Err(Error::Invalid(format!(
                    "unknown GitHub App permission name '{name}' (expected e.g. contents, issues, pull_requests)"
                )));
            }
        }
        if let Some(tools) = &mut self.tools {
            *tools = tools.iter().map(|t| t.trim().to_owned()).filter(|t| !t.is_empty()).collect();
        }
        Ok(self)
    }

    pub fn parse(value: &Value) -> Result<Self> {
        Self::deserialize(value).map_err(|e| Error::Invalid(e.to_string()))?.check()
    }
}

/// Server name → limit, `None` = denied.
pub type AccessMap = BTreeMap<String, Option<AccessLimit>>;

/// A step's or pool entry's `mcp_access`.
pub fn parse_access(value: &Value) -> Result<AccessMap> {
    let Value::Object(servers) = value else {
        return Err(Error::Invalid("mcp_access must be a mapping of server name to access level".into()));
    };
    let parse = |(name, limit): (&String, &Value)| match limit {
        Value::Null => Ok((name.clone(), None)),
        limit => AccessLimit::parse(limit)
            .map(|l| (name.clone(), Some(l)))
            .map_err(|e| Error::Invalid(format!("mcp_access.{name}: {e}"))),
    };
    servers.iter().map(parse).collect()
}

/// Check a step's `github_fallback_app`. The name is fixed when the workflow is
/// saved: a template must not choose an App.
pub fn check_fallback_app(name: Option<&str>, repositories: &[String]) -> Result<()> {
    let Some(name) = name.filter(|name| !name.trim().is_empty()) else { return Ok(()) };
    if !name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-') {
        return Err(Error::Invalid(format!("github_fallback_app: '{name}' is not the name of a GitHub App")));
    }
    if repositories.is_empty() {
        return Err(Error::Invalid("github_fallback_app needs github_repositories: where the App may write".into()));
    }
    Ok(())
}

/// What an agent may do on one server in one step.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct EffectiveAccess {
    /// A tool must match a glob in every layer.
    pub tool_layers: Vec<Vec<String>>,
    pub permissions: Option<Permissions>,
    pub git_read: bool,
}

impl EffectiveAccess {
    /// Intersect `layers`; the error says why nothing is left. The server's
    /// own ceiling is applied by the caller.
    pub fn of<'a>(layers: impl IntoIterator<Item = Option<&'a AccessLimit>>) -> Result<Self, &'static str> {
        let mut effective = Self { git_read: true, ..Self::default() };
        for layer in layers {
            let layer = layer.ok_or("denied for this use")?;
            effective.tool_layers.extend(layer.tools.clone());
            if let Some(limit) = &layer.permissions {
                effective.permissions = Some(match effective.permissions {
                    None => limit.clone(),
                    Some(have) => have.into_iter().filter_map(|(k, v)| limit.get(&k).map(|l| (k, v.min(*l)))).collect(),
                });
            }
            effective.git_read &= layer.git_read;
        }
        if effective.permissions.as_ref().is_some_and(BTreeMap::is_empty) {
            return Err("no GitHub permission left");
        }
        if effective.tool_layers.iter().any(Vec::is_empty) {
            return Err("no tool left");
        }
        effective.git_read &= effective.permissions.as_ref().is_none_or(|p| p.contains_key("contents"));
        Ok(effective)
    }

    pub fn narrows(&self) -> bool {
        !self.tool_layers.is_empty() || self.permissions.is_some()
    }
}

/// The access presets the editor offers for a GitHub App server whose own
/// tool ceiling is `ceiling`.
pub fn github_presets(ceiling: Option<&[String]>) -> Value {
    carrier_core::json!({
        "full": {"tools": null, "permissions": null, "git_read": true},
        "read_write": {
            "tools": ceiling,
            "permissions": {
                "contents": "write", "pull_requests": "write", "issues": "write",
                "checks": "read", "statuses": "read", "actions": "read", "metadata": "read",
            },
            "git_read": true,
        },
        "read_only": {
            "tools": ["get_*", "list_*", "search_*", "*_read"],
            "permissions": {
                "contents": "read", "pull_requests": "read", "issues": "read",
                "checks": "read", "statuses": "read", "actions": "read", "metadata": "read",
            },
            "git_read": true,
        },
        "issues": {
            "tools": [
                "get_issue*", "list_issue*", "search_issues", "add_issue_comment", "create_issue", "update_issue", "get_me",
            ],
            "permissions": {"issues": "write", "metadata": "read"},
            "git_read": false,
        },
    })
}

#[cfg(test)]
mod tests {
    use carrier_core::json;

    use super::*;

    fn intersect(layers: &[Value]) -> Result<EffectiveAccess, &'static str> {
        let parsed: Vec<_> = layers.iter().map(|l| (!l.is_null()).then(|| AccessLimit::parse(l).unwrap())).collect();
        EffectiveAccess::of(parsed.iter().map(Option::as_ref))
    }

    #[test]
    fn layers_only_narrow() {
        let all = intersect(&[]).unwrap();
        assert!(!all.narrows() && all.git_read);
        let both = intersect(&[
            json!({"tools": ["get_*"], "permissions": {"contents": "write", "issues": "read"}}),
            json!({"tools": ["*_issue"], "permissions": {"contents": "read", "checks": "read"}}),
        ])
        .unwrap();
        assert_eq!(both.tool_layers, [["get_*"], ["*_issue"]]);
        assert_eq!(json!(both.permissions), json!({"contents": "read"}));
        assert!(both.git_read);
        assert!(!intersect(&[json!({"permissions": {"issues": "write"}})]).unwrap().git_read);
        assert!(!intersect(&[json!({"git_read": false})]).unwrap().git_read);
    }

    #[test]
    fn nothing_left_withholds_the_server() {
        assert_eq!(intersect(&[json!({}), Value::Null]), Err("denied for this use"));
        assert_eq!(intersect(&[json!({"tools": [" "]})]), Err("no tool left"));
        let apart = [json!({"permissions": {"issues": "read"}}), json!({"permissions": {"checks": "read"}})];
        assert_eq!(intersect(&apart), Err("no GitHub permission left"));
    }

    #[test]
    fn mistakes_are_named() {
        for (value, says) in [
            (json!(["github"]), "must be a mapping"),
            (
                json!({"github": {"permissions": {"Contents": "read"}}}),
                "mcp_access.github: unknown GitHub App permission name 'Contents'",
            ),
            (json!({"github": {"permissions": {"contents": "admin"}}}), "mcp_access.github"),
        ] {
            let error = parse_access(&value).unwrap_err().to_string();
            assert!(error.contains(says), "{error}");
        }
        assert_eq!(parse_access(&json!({"github": null})).unwrap()["github"], None);
    }
}
