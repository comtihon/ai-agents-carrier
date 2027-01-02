use std::collections::BTreeSet;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Visibility {
    /// Also what a document stored before visibility existed loads as.
    #[default]
    Public,
    Team,
    Private,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GrantAccess {
    #[default]
    Read,
    ReadWrite,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GranteeType {
    User,
    Workflow,
}

/// Access for someone a resource's visibility leaves out.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Grant {
    pub id: String,
    pub grantee_type: GranteeType,
    pub grantee_id: String,
    #[serde(default)]
    pub grantee_name: Option<String>,
    #[serde(default)]
    pub access: GrantAccess,
    #[serde(default)]
    pub granted_by: Option<String>,
    #[serde(default)]
    pub granted_by_name: Option<String>,
    #[serde(default)]
    pub granted_at: Option<DateTime<Utc>>,
}

/// Owner, visibility and grants; flattened into every owned definition.
///
/// `can_edit`, `team_name` and `granted_access` depend on the caller: the API
/// adds them to responses, they are never stored.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Ownership {
    pub visibility: Visibility,
    pub owner_id: Option<String>,
    pub owner_name: Option<String>,
    pub team_id: Option<String>,
    pub grants: Vec<Grant>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Permission {
    Access,
    Read,
    Write,
    Delete,
    Admin,
    SuperAdmin,
    /// Work with an agent in a chat session, which is as good as a shell on its
    /// machine. No other permission includes it.
    ChatSessions,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TeamRole {
    Member,
    Admin,
}

/// Which approvals a user may answer.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalLevel {
    /// Every one they see.
    #[default]
    All,
    /// Those of their team's and their own workflows, and those that name them.
    Team,
    /// Those that name them.
    Personal,
    None,
}

/// An authenticated user.
#[derive(Debug, Clone, PartialEq)]
pub struct Subject {
    pub id: String,
    pub name: Option<String>,
    pub email: Option<String>,
    pub is_super_admin: bool,
    pub team: Option<(String, TeamRole)>,
    pub roles: BTreeSet<String>,
    pub approvals: ApprovalLevel,
}

impl Subject {
    /// Whether one of `names` is their id or email.
    pub fn is_named(&self, names: &[String]) -> bool {
        let is_them =
            |name: &str| name == self.id || self.email.as_ref().is_some_and(|email| email.eq_ignore_ascii_case(name));
        names.iter().map(|name| name.trim()).any(|name| !name.is_empty() && is_them(name))
    }
}

/// Who performs an operation. Passed explicitly to every use case, so code
/// that forgot to authenticate does not compile instead of acting as carrier.
#[derive(Debug, Clone, PartialEq)]
pub enum Caller {
    /// Carrier itself (a trigger, recovery, an agent callback), or everyone
    /// when authentication is switched off. Sees and may change everything.
    System,
    /// The static management API key: no person behind it, public resources only.
    ApiKey {
        permissions: BTreeSet<Permission>,
    },
    User {
        subject: Subject,
        permissions: BTreeSet<Permission>,
    },
}

impl Caller {
    pub fn has(&self, permission: Permission) -> bool {
        match self {
            Self::System => true,
            Self::ApiKey { permissions } | Self::User { permissions, .. } => permissions.contains(&permission),
        }
    }

    pub fn require(&self, permission: Permission) -> crate::Result<()> {
        if self.has(permission) {
            return Ok(());
        }
        let name = serde_json::to_value(permission).ok();
        let name = name.as_ref().and_then(|v| v.as_str()).unwrap_or_default();
        Err(crate::Error::Forbidden(format!("Missing '{name}' permission")))
    }

    pub fn subject(&self) -> Option<&Subject> {
        match self {
            Self::User { subject, .. } => Some(subject),
            Self::System | Self::ApiKey { .. } => None,
        }
    }
}
