//! From roles of the identity provider to carrier's permissions.

use std::collections::BTreeSet;

use carrier_core::model::{Caller, Permission};
use carrier_core::{Error, Object, Result, Value};

/// Role names per permission, as the deployment configures them.
#[derive(Debug, Clone, Default)]
pub struct PolicyConfig {
    /// Off: every authenticated user may do everything (shadow mode).
    pub enforce: bool,
    /// Whose `urn:zitadel:iam:org:project:<id>:roles` claim to read.
    pub project_id: Option<String>,
    pub access: Vec<String>,
    pub read: Vec<String>,
    pub write: Vec<String>,
    pub delete: Vec<String>,
    pub admin: Vec<String>,
    /// Empty: the admin roles.
    pub super_admin: Vec<String>,
    /// Empty: nobody.
    pub chat_sessions: Vec<String>,
    pub deny: Vec<String>,
}

/// Maps roles onto permissions.
///
/// `access` is an allow list, so a role added to a shared identity provider
/// gets nothing until it is listed. A denied role overrides every other one,
/// so a customer role that ends up on an allow list by mistake still gets
/// nothing.
#[derive(Debug, Clone, Default)]
pub struct AuthorizationPolicy {
    enforce: bool,
    project_id: Option<String>,
    access: BTreeSet<String>,
    deny: BTreeSet<String>,
    chat_sessions: BTreeSet<String>,
    graded: Vec<(Permission, BTreeSet<String>)>,
}

/// What a caller may do, and what it could do if roles were enforced.
#[derive(Debug, Clone, PartialEq)]
pub struct Verdict {
    pub permissions: BTreeSet<Permission>,
    /// From the roles alone. Super-admin status always comes from here: shadow
    /// mode must not show everyone's private resources to everyone.
    pub strict: BTreeSet<Permission>,
}

/// What shadow mode gives to everybody. [`Permission::ChatSessions`] is not
/// among them: it opens a shell on somebody's machine.
const ALL: [Permission; 6] = [
    Permission::Access,
    Permission::Read,
    Permission::Write,
    Permission::Delete,
    Permission::Admin,
    Permission::SuperAdmin,
];

impl AuthorizationPolicy {
    pub fn new(config: &PolicyConfig) -> Self {
        let roles = |names: &[String]| -> BTreeSet<String> {
            names.iter().map(|r| r.trim().to_owned()).filter(|r| !r.is_empty()).collect()
        };
        let admin = roles(&config.admin);
        let super_admin = Some(roles(&config.super_admin)).filter(|r| !r.is_empty());
        let policy = Self {
            enforce: config.enforce,
            project_id: config.project_id.clone(),
            access: roles(&config.access),
            deny: roles(&config.deny),
            chat_sessions: roles(&config.chat_sessions),
            graded: vec![
                (Permission::Read, roles(&config.read)),
                (Permission::Write, roles(&config.write)),
                (Permission::Delete, roles(&config.delete)),
                (Permission::SuperAdmin, super_admin.unwrap_or_else(|| admin.clone())),
                (Permission::Admin, admin),
            ],
        };
        if !policy.enforce {
            tracing::warn!(
                "AUTH_ENFORCE_PERMISSIONS is false: every authenticated caller has full access. Set it to true and \
                 configure AUTH_ACCESS_ROLES / AUTH_READ_ROLES / AUTH_WRITE_ROLES / AUTH_DELETE_ROLES / \
                 AUTH_ADMIN_ROLES."
            );
        } else if policy.access.is_empty() {
            tracing::error!(
                "AUTH_ENFORCE_PERMISSIONS is true but AUTH_ACCESS_ROLES is empty: every request will be rejected. \
                 Configure the roles that may reach this API."
            );
        }
        policy
    }

    pub fn enforced(&self) -> bool {
        self.enforce
    }

    /// What the holder of `roles` may do.
    pub fn evaluate(&self, roles: &BTreeSet<String>) -> Verdict {
        let mut strict = BTreeSet::new();
        if roles.is_disjoint(&self.deny) && !roles.is_disjoint(&self.access) {
            strict.insert(Permission::Access);
            strict.extend(self.graded.iter().filter(|(_, allowed)| !roles.is_disjoint(allowed)).map(|(p, _)| *p));
        }
        let mut permissions = if self.enforce { strict.clone() } else { ALL.into() };
        let may_chat = roles.is_disjoint(&self.deny) && !roles.is_disjoint(&self.chat_sessions);
        // An agent can do all of that for whoever talks to it.
        let needed = [Permission::Access, Permission::Read, Permission::Write, Permission::Delete];
        for granted in [&mut permissions, &mut strict] {
            if may_chat && needed.iter().all(|permission| granted.contains(permission)) {
                granted.insert(Permission::ChatSessions);
            }
        }
        Verdict { permissions, strict }
    }

    /// The denied ones among `roles`.
    pub fn denied(&self, roles: &BTreeSet<String>) -> BTreeSet<String> {
        roles & &self.deny
    }

    /// Role names in a validated token's claims. A claim of an unknown shape
    /// yields none.
    pub fn roles_of(&self, claims: &Object) -> BTreeSet<String> {
        let own = self.project_id.as_ref().map(|id| format!("{PROJECT_ROLES}:{id}:roles"));
        for claim in ["roles"].into_iter().chain(own.as_deref()) {
            let roles = claims.get(claim).map(role_names).unwrap_or_default();
            if !roles.is_empty() {
                return roles;
            }
        }
        let any = claims.iter().filter(|(k, _)| k.starts_with(PROJECT_ROLES) && k.ends_with(":roles"));
        any.flat_map(|(_, v)| role_names(v)).collect()
    }

    /// The holder of the static management key. Nobody in particular, so it
    /// never gets a permission that must be traced to a person.
    pub fn api_key_caller(&self) -> Caller {
        Caller::ApiKey { permissions: ALL.into_iter().filter(|p| *p < Permission::Admin).collect() }
    }
}

/// Claim (prefix) with the roles granted on one Zitadel project.
const PROJECT_ROLES: &str = "urn:zitadel:iam:org:project";

fn role_names(claim: &Value) -> BTreeSet<String> {
    match claim {
        Value::Object(by_name) => by_name.keys().cloned().collect(),
        Value::Array(names) => names.iter().filter_map(Value::as_str).map(str::to_owned).collect(),
        Value::String(names) => names.split_whitespace().map(str::to_owned).collect(),
        _ => BTreeSet::new(),
    }
}

/// The permission an HTTP method needs. Derived, not declared per route, so a
/// new route is protected without anyone thinking of it; an unknown method
/// needs WRITE.
pub fn permission_for_method(method: &str) -> Permission {
    match method.to_ascii_uppercase().as_str() {
        "GET" | "HEAD" | "OPTIONS" => Permission::Read,
        "DELETE" => Permission::Delete,
        _ => Permission::Write,
    }
}

/// Storing code a model wrote needs ADMIN: nobody has read it, and the
/// instruction behind it may be hostile. Running code an administrator stored
/// does not. `what` names it: "a generated transform".
pub fn require_generated_code(caller: &Caller, what: &str) -> Result<()> {
    if caller.has(Permission::Admin) {
        return Ok(());
    }
    Err(Error::Forbidden(format!(
        "Storing {what} requires admin permission. A tier-2 sheet binding holds Python that a language model wrote \
         from an instruction, and which this backend then executes. A tier-1 binding (a form: no code) needs only \
         WRITE, and running or previewing a binding an administrator activated needs no special permission at all."
    )))
}

#[cfg(test)]
#[path = "policy_tests.rs"]
mod tests;
