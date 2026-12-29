//! From an `Authorization` header to a [`Caller`].

use std::sync::Arc;

use carrier_core::model::{Caller, Permission, Subject};
use carrier_core::{Error, Object, Result, Value};
use carrier_net::jws;

use crate::directory::Directory;
use crate::login::{effective_roles, LoginDecision, LoginService};
use crate::oidc::TokenValidator;
use crate::policy::{permission_for_method, AuthorizationPolicy};
use crate::public_paths::is_public;

/// Authenticates requests of people and of the management API key.
pub struct Authenticator {
    /// `None`: authentication is off and everyone is [`Caller::System`].
    tokens: Option<TokenValidator>,
    policy: Arc<AuthorizationPolicy>,
    directory: Option<Arc<Directory>>,
    login: Option<Arc<LoginService>>,
    management_key: Option<String>,
}

/// The token of an `Authorization: Bearer` header.
pub fn bearer(header: Option<&str>) -> Option<&str> {
    header?.strip_prefix("Bearer ").filter(|t| !t.trim().is_empty())
}

impl Authenticator {
    /// `management_key`: the static key for the management MCP endpoint; blank
    /// counts as none.
    pub fn new(
        tokens: Option<TokenValidator>,
        policy: Arc<AuthorizationPolicy>,
        directory: Option<Arc<Directory>>,
        login: Option<Arc<LoginService>>,
        management_key: Option<&str>,
    ) -> Self {
        let management_key = management_key.map(str::trim).filter(|k| !k.is_empty()).map(str::to_owned);
        Self { tokens, policy, directory, login, management_key }
    }

    /// Whether users have to authenticate.
    pub fn enabled(&self) -> bool {
        self.tokens.is_some()
    }

    /// The caller of an HTTP request, allowed to use its method. `Ok(None)`
    /// for a public path: its handler authenticates the request itself.
    pub async fn request(&self, method: &str, path: &str, authorization: Option<&str>) -> Result<Option<Caller>> {
        if is_public(method, path) {
            return Ok(None);
        }
        let Some(tokens) = &self.tokens else { return Ok(Some(Caller::System)) };
        let token = bearer(authorization)
            .ok_or_else(|| Error::Unauthorized("Missing or malformed Authorization header".into()))?;
        let needed = permission_for_method(method);
        let caller = self.user(tokens, token, needed, &format!("{method} {path}")).await?;
        caller.require(needed)?;
        Ok(Some(caller))
    }

    /// The caller of the management MCP endpoint. Refuses everyone when there
    /// is neither a key nor user authentication: the endpoint is for external
    /// clients and can delete workflows.
    pub async fn management(&self, authorization: Option<&str>) -> Result<Caller> {
        let unauthorized = || Error::Unauthorized("Unauthorized".into());
        let token = bearer(authorization).ok_or_else(unauthorized)?;
        if self.management_key.as_deref().is_some_and(|key| secrets_match(token, key)) {
            return Ok(self.policy.api_key_caller());
        }
        let tokens = self.tokens.as_ref().ok_or_else(unauthorized)?;
        self.user(tokens, token, Permission::Access, "management MCP").await
    }

    /// The user behind `token`. `needed` and `what` are for the log of shadow
    /// mode only.
    async fn user(&self, tokens: &TokenValidator, token: &str, needed: Permission, what: &str) -> Result<Caller> {
        let claims = tokens.validate(token).await.inspect_err(|error| tracing::warn!("auth rejected: {error}"))?;
        let decision = match &self.login {
            Some(login) => login.decide(token, &claims).await,
            None => None,
        };
        let roles = effective_roles(&self.policy, &claims, decision.as_deref());
        let verdict = self.policy.evaluate(&roles);
        let mut subject = subject_of(&claims, decision.as_deref())?;

        if !verdict.strict.contains(&needed) || !verdict.strict.contains(&Permission::Access) {
            // Without enforcement this is how to find out who would be locked
            // out, before anyone is.
            let denied = self.policy.denied(&roles);
            let mode = if self.policy.enforced() { "rejected" } else { "would be rejected if roles were enforced" };
            tracing::warn!(user = %subject.id, ?roles, ?denied, ?needed, "authorization of {what} {mode}");
        }
        if !verdict.permissions.contains(&Permission::Access) {
            return Err(Error::Forbidden("Not authorized to access this service".into()));
        }
        subject.is_super_admin = verdict.strict.contains(&Permission::SuperAdmin);
        subject.roles = roles;
        if let Some(directory) = &self.directory {
            subject = directory.resolve(subject).await;
        }
        Ok(Caller::User { subject, permissions: verdict.permissions })
    }
}

fn subject_of(claims: &Object, decision: Option<&LoginDecision>) -> Result<Subject> {
    let text = |name: &str| claims.get(name).and_then(Value::as_str).filter(|t| !t.is_empty()).map(str::to_owned);
    let id = text("sub").ok_or_else(|| Error::Unauthorized("Invalid token: it names no subject".into()))?;
    let name = || text("name").or_else(|| text("preferred_username")).or_else(|| text("email"));
    Ok(Subject {
        id,
        name: decision.and_then(|d| d.name.clone()).or_else(name),
        email: decision.and_then(|d| d.email.clone()).or_else(|| text("email")),
        is_super_admin: false,
        approvals: Default::default(),
        team: None,
        roles: Default::default(),
    })
}

/// Compare a presented secret in constant time.
pub fn secrets_match(presented: &str, expected: &str) -> bool {
    // Comparing MACs under a fixed key hides the length as well.
    let tag = jws::hmac_sha256(b"carrier", expected.as_bytes());
    !expected.is_empty() && jws::hmac_sha256_matches(b"carrier", presented.as_bytes(), &tag)
}

#[cfg(test)]
#[path = "authenticate_tests.rs"]
mod tests;
