use std::collections::BTreeMap;
use std::time::Duration;

use serde::Deserialize;

use super::documents::ServiceIdentity;
use crate::reader::settings;
use crate::Secret;

settings! {
    /// Validation of users' access tokens. Off: everyone may do everything.
    OAuth {
        enabled: bool = flag("OAUTH_ENABLED", false),
        /// `None`: discovered from the issuer.
        jwks_url: Option<String> = optional("OAUTH_JWKS_URL"),
        issuer: Option<String> = optional("OAUTH_ISSUER"),
        /// Accepted audiences; a token needs one of them. Empty: not checked.
        audience: Vec<String> = list("OAUTH_AUDIENCE", &[]),
        /// `None`: `<issuer>/oidc/v1/userinfo`.
        userinfo_url: Option<String> = optional("OAUTH_USERINFO_URL"),
        /// Add userinfo claims to a validated token's own.
        userinfo_claims: bool = flag("OAUTH_USERINFO_CLAIMS", false),
        algorithms: Vec<String> = list("OAUTH_ALGORITHMS", &["RS256"]),
    }
}

settings! {
    /// Role names of the identity provider and what they allow.
    Authorization {
        enforce: bool = flag("AUTH_ENFORCE_PERMISSIONS", false),
        /// For the `urn:zitadel:iam:org:project:<id>:roles` claim.
        project_id: Option<String> = optional("AUTH_PROJECT_ID"),
        /// Allow list of who may reach the API at all.
        access_roles: Vec<String> = list("AUTH_ACCESS_ROLES", &[]),
        read_roles: Vec<String> = list("AUTH_READ_ROLES", &[]),
        write_roles: Vec<String> = list("AUTH_WRITE_ROLES", &[]),
        delete_roles: Vec<String> = list("AUTH_DELETE_ROLES", &[]),
        admin_roles: Vec<String> = list("AUTH_ADMIN_ROLES", &[]),
        /// Empty: the admin roles.
        super_admin_roles: Vec<String> = list("AUTH_SUPER_ADMIN_ROLES", &[]),
        /// Who may open chat sessions. Empty: nobody, also while permissions
        /// are not enforced.
        chat_session_roles: Vec<String> = list("AUTH_CHAT_SESSION_ROLES", &[]),
        /// Any of these denies everything. `[]` disables the list.
        deny_roles: Vec<String> = list(
            "AUTH_DENY_ROLES",
            &["CLIENT", "CLIENT_ADMIN", "CLIENT_PROJECT_MANAGER", "CLIENT_VIEWER", "ORG_USER_MANAGER"]
        ),
    }
}

settings! {
    /// JavaScript that maps a user's claims to roles, profile and team.
    LoginScript {
        inline: Option<String> = optional("AUTH_LOGIN_SCRIPT"),
        path: Option<String> = optional("AUTH_LOGIN_SCRIPT_PATH"),
        timeout_ms: u64 = number("AUTH_LOGIN_SCRIPT_TIMEOUT_MS", 1000, 1..=60_000),
    }
}

settings! {
    /// Carrier's own identities at other services (OAuth2 JWT bearer grant).
    /// The flat variables describe one identity named `default`.
    ServiceAuth {
        enabled: bool = flag("SERVICE_AUTH_ENABLED", false),
        declared: Vec<ServiceIdentity> = json("SERVICE_AUTH_IDENTITIES", "a JSON array of identity objects"),
        default_identity: Option<String> = optional("SERVICE_AUTH_DEFAULT_IDENTITY"),
        token_url: Option<String> = optional("SERVICE_AUTH_TOKEN_URL"),
        client_id: Option<String> = optional("SERVICE_AUTH_CLIENT_ID"),
        key_id: Option<String> = optional("SERVICE_AUTH_KEY_ID"),
        private_key: Option<Secret> = secret("SERVICE_AUTH_PRIVATE_KEY"),
        audience: Option<String> = optional("SERVICE_AUTH_AUDIENCE"),
        scopes: String = text("SERVICE_AUTH_SCOPES", "openid"),
        /// Hosts the minted token may be sent to; subdomains match.
        allowed_hosts: Vec<String> = list("SERVICE_IDENTITY_ALLOWED_HOSTS", &[]),
    }
}

impl ServiceAuth {
    /// Every identity in declaration order. The flat one comes first unless a
    /// declared entry replaces it.
    pub fn identities(&self) -> Vec<ServiceIdentity> {
        let mut all: Vec<ServiceIdentity> = Vec::new();
        let flat = [&self.token_url, &self.client_id, &self.audience, &self.key_id];
        // Any flat field at all means an identity was intended: a half-filled
        // one is reported field by field instead of as "none configured".
        if flat.iter().any(|f| f.is_some()) || self.private_key.is_some() {
            all.push(ServiceIdentity {
                name: ServiceIdentity::DEFAULT.into(),
                token_url: self.token_url.clone().unwrap_or_default(),
                client_id: self.client_id.clone().unwrap_or_default(),
                audience: self.audience.clone().unwrap_or_default(),
                scopes: self.scopes.clone(),
                key_id: self.key_id.clone(),
                private_key: self.private_key.clone(),
                private_key_env: None,
            });
        }
        for identity in &self.declared {
            all.retain(|i| i.name != identity.name);
            all.push(identity.clone());
        }
        all
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SecretsBackend {
    #[default]
    Env,
    Gsm,
}

settings! {
    /// Where secrets are read from. See [`crate::Secrets`].
    SecretsConfig {
        source: SecretsBackend = choice("SECRETS_SOURCE", "env, gsm"),
        /// Configuration name to Secret Manager reference.
        refs: BTreeMap<String, String> =
            json("SECRET_REFS", "a JSON object of {NAME: secret reference}"),
        project: Option<String> = optional("SECRETS_GSM_PROJECT"),
        google_cloud_project: Option<String> = optional("GOOGLE_CLOUD_PROJECT"),
        cache_ttl: Duration = seconds("SECRETS_CACHE_TTL_SECONDS", 300.0, 0.0),
    }
}
