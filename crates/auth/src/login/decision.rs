use std::collections::BTreeSet;

use carrier_core::model::TeamRole;
use carrier_core::{Object, Value};

const MAX_ROLES: usize = 256;
const MAX_TEXT: usize = 512;

/// A team, by id or by name. One that is named but does not exist is created.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TeamRef {
    Id(String),
    Name(String),
}

/// What happens to the stored membership.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum TeamDecision {
    #[default]
    Keep,
    /// In no team.
    Clear,
    Assign(TeamRef, TeamRole),
}

/// What a login script decided. `None` changes nothing.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LoginDecision {
    /// Replace the token's roles.
    pub roles: Option<BTreeSet<String>>,
    pub name: Option<String>,
    pub email: Option<String>,
    pub team: TeamDecision,
}

fn kind_of(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn text(value: &Value, what: &str) -> Result<String, String> {
    let text = value.as_str().ok_or_else(|| format!("{what} must be a string, got {}", kind_of(value)))?.trim();
    if text.is_empty() {
        return Err(format!("{what} must not be empty"));
    }
    if text.chars().count() > MAX_TEXT {
        return Err(format!("{what} is longer than {MAX_TEXT} characters"));
    }
    Ok(text.to_owned())
}

/// Refuse unknown keys, so that a typo does not silently do nothing.
fn only(fields: &Object, known: &[&str], message: &str) -> Result<(), String> {
    let mut unknown: Vec<_> = fields.keys().map(String::as_str).filter(|k| !known.contains(k)).collect();
    unknown.sort_unstable();
    if unknown.is_empty() {
        Ok(())
    } else {
        Err(format!("{message}: {}", unknown.join(", ")))
    }
}

fn roles(value: &Value) -> Result<BTreeSet<String>, String> {
    let items = value.as_array().ok_or_else(|| format!("roles must be an array of strings, got {}", kind_of(value)))?;
    if items.len() > MAX_ROLES {
        return Err(format!("roles holds more than {MAX_ROLES} entries"));
    }
    items.iter().map(|role| text(role, "every role")).collect()
}

fn team(value: &Value) -> Result<TeamDecision, String> {
    if value.is_null() {
        return Ok(TeamDecision::Clear);
    }
    let fields = value.as_object().ok_or_else(|| format!("team must be an object or null, got {}", kind_of(value)))?;
    only(fields, &["id", "name", "role"], "team has unknown field(s)")?;
    let given = |name: &str| fields.get(name).filter(|v| !v.is_null());
    let role = match given("role").map(Value::as_str) {
        None | Some(Some("member")) => TeamRole::Member,
        Some(Some("admin")) => TeamRole::Admin,
        _ => return Err("team.role must be one of member, admin".into()),
    };
    let team = match (given("id"), given("name")) {
        (Some(id), None) => TeamRef::Id(text(id, "team.id")?),
        (None, Some(name)) => TeamRef::Name(text(name, "team.name")?),
        _ => return Err("team must name exactly one of 'id' or 'name'".into()),
    };
    Ok(TeamDecision::Assign(team, role))
}

impl LoginDecision {
    /// Read what `onLogin` returned. `null` changes nothing. Any deviation
    /// rejects the whole result rather than applying part of it.
    pub fn parse(value: &Value) -> Result<Self, String> {
        if value.is_null() {
            return Ok(Self::default());
        }
        let fields =
            value.as_object().ok_or_else(|| format!("onLogin must return an object, got {}", kind_of(value)))?;
        only(fields, &["roles", "name", "email", "team"], "unknown field(s) in result")?;
        let given = |name: &str| fields.get(name).filter(|v| !v.is_null());
        Ok(Self {
            roles: given("roles").map(roles).transpose()?,
            name: given("name").map(|v| text(v, "name")).transpose()?,
            email: given("email").map(|v| text(v, "email")).transpose()?,
            team: fields.get("team").map(team).transpose()?.unwrap_or_default(),
        })
    }
}
