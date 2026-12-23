//! Turning an auth block into what a request sends, and an author's auth block
//! into what is stored.

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use base64::engine::general_purpose::STANDARD;
use base64::Engine;

use carrier_core::ports::ServiceIdentity;
use carrier_core::{Error, Result, Value};
use carrier_net::binding::{check_secret_target, url_host};
use carrier_net::egress::{check_google_target, host_matches};
use carrier_net::gcp::AccessTokens;
use carrier_net::mask::masker;

use crate::model::{DataSourceAuth, SecretRefs};

/// Stands in for a stored secret in every response. Sent back in an update, it
/// keeps the stored secret.
pub const REDACTED_SECRET: &str = "********";

/// Secrets the backend holds or seals for data sources.
#[async_trait]
pub trait SecretVault: Send + Sync {
    /// A configuration key that may be used as a credential; `None` when it is
    /// not set or not of that kind.
    async fn config(&self, key: &str) -> Result<Option<String>>;
    /// A Secret Manager reference, `<secret>[#prop][@version]`.
    async fn reference(&self, reference: &str) -> Result<Option<String>>;
    /// Encrypt; the result (`kms1:…`) opens only with the same `context`.
    async fn seal(&self, value: &str, context: &str) -> Result<String>;
    async fn open(&self, sealed: &str, context: &str) -> Result<String>;
}

/// How secrets of data sources are stored.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SecretStorage {
    /// As entered.
    #[default]
    Plaintext,
    /// As a reference or sealed, never as a usable value.
    Protected,
}

/// The deployment's rules for credentials. Every list is closed by default.
#[derive(Debug, Clone, Default)]
pub struct CredentialPolicy {
    pub storage: SecretStorage,
    /// `SECRET_HOST_BINDINGS`: the hosts each configuration key or secret
    /// reference may be sent to.
    pub host_bindings: BTreeMap<String, Vec<String>>,
}

/// The service account documents are shared with.
#[derive(Clone)]
pub struct WorkspaceAccount {
    pub email: String,
    /// Mints tokens *for that account*.
    pub tokens: Arc<dyn AccessTokens>,
    /// Scopes an auth block may choose from; never widened by it.
    pub scopes: Vec<String>,
}

/// Google access of the deployment.
#[derive(Clone, Default)]
pub struct GoogleAccess {
    /// The backend's own identity, for BigQuery.
    pub own: Option<Arc<dyn AccessTokens>>,
    /// Project queries are billed to unless the source names one.
    pub project: Option<String>,
    /// For Sheets and Drive.
    pub workspace: Option<WorkspaceAccount>,
}

/// Reads a Drive file's name and type, never its contents.
pub const DRIVE_METADATA_SCOPE: &str = "https://www.googleapis.com/auth/drive.metadata.readonly";

/// Default of `GOOGLE_IMPERSONATE_SCOPES`.
pub const WORKSPACE_SCOPES: [&str; 3] = [
    "https://www.googleapis.com/auth/spreadsheets",
    "https://www.googleapis.com/auth/drive.file",
    DRIVE_METADATA_SCOPE,
];

const NO_WORKSPACE: &str = "Google auth is not configured on this backend — set GOOGLE_IMPERSONATE_SA to the service \
                            account documents are shared with.";

/// What a request carries. Lives for one request only.
#[derive(Default)]
pub(crate) struct Attached {
    pub header: Option<(String, String)>,
    pub query: Option<(String, String)>,
}

impl Attached {
    fn bearer(token: &str) -> Self {
        Self { header: Some(("Authorization".into(), format!("Bearer {token}"))), query: None }
    }
}

/// Every credential a data source can use.
#[derive(Clone)]
pub struct Credentials {
    identities: Arc<dyn ServiceIdentity>,
    vault: Arc<dyn SecretVault>,
    google: GoogleAccess,
    policy: CredentialPolicy,
}

fn seal_context(bound_host: Option<&str>) -> String {
    format!("carrier-ds:{}", bound_host.unwrap_or_default().to_lowercase())
}

fn given(value: &Option<String>) -> Option<&str> {
    value.as_deref().map(str::trim).filter(|v| !v.is_empty())
}

impl Credentials {
    pub fn new(
        identities: Arc<dyn ServiceIdentity>,
        vault: Arc<dyn SecretVault>,
        google: GoogleAccess,
        policy: CredentialPolicy,
    ) -> Self {
        Self { identities, vault, google, policy }
    }

    pub(crate) fn google(&self) -> &GoogleAccess {
        &self.google
    }

    /// The credential of `auth` for one request to `url`. Everything is
    /// checked against the host before anything is minted or read.
    pub(crate) async fn attach(&self, auth: &DataSourceAuth, url: &str) -> Result<Attached> {
        match auth {
            DataSourceAuth::None => return Ok(Attached::default()),
            DataSourceAuth::ServiceIdentity { identity } => {
                return Ok(Attached::bearer(&self.identities.token(identity.as_deref(), url).await?));
            }
            DataSourceAuth::Google { scopes, .. } => {
                check_google_target(url)?;
                return Ok(Attached::bearer(&self.workspace_token(scopes).await?));
            }
            _ => {}
        }
        let secret = self.secret(auth, url).await?;
        // Whatever goes wrong next, no error or log line may quote it.
        masker().add(&secret);
        Ok(match auth {
            DataSourceAuth::Basic { username, .. } => {
                let pair = STANDARD.encode(format!("{username}:{secret}"));
                masker().add(&pair);
                Attached { header: Some(("Authorization".into(), format!("Basic {pair}"))), query: None }
            }
            DataSourceAuth::Header { header_name, .. } => {
                Attached { header: Some((header_name.clone(), secret)), query: None }
            }
            DataSourceAuth::Query { param_name, .. } => {
                masker().add_query_param(param_name);
                Attached { header: None, query: Some((param_name.clone(), secret)) }
            }
            _ => Attached::bearer(&secret),
        })
    }

    async fn secret(&self, auth: &DataSourceAuth, url: &str) -> Result<String> {
        let Some(slot) = auth.secret() else { return Ok(String::new()) };
        let bound = slot.refs.bound_host.as_deref();
        check_secret_target(bound, url)?;
        let (what, value) = if let Some(key) = given(&slot.refs.from_config) {
            self.check_binding(key, url)?;
            (format!("config key '{key}'"), self.vault.config(key).await?)
        } else if let Some(reference) = given(&slot.refs.secret_ref) {
            self.check_binding(reference, url)?;
            (format!("secret reference '{reference}'"), self.vault.reference(reference).await?)
        } else if let Some(sealed) = given(&slot.refs.secret_enc) {
            ("encrypted credential".to_owned(), Some(self.vault.open(sealed, &seal_context(bound)).await?))
        } else {
            (format!("auth.{}", slot.field), Some(slot.value.to_owned()))
        };
        value
            .filter(|v| !v.is_empty())
            .ok_or_else(|| Error::Invalid(format!("{what} of this data source cannot be resolved")))
    }

    /// A secret of the backend goes only to the hosts an operator bound it to.
    fn check_binding(&self, name: &str, url: &str) -> Result<()> {
        let hosts = self.policy.host_bindings.get(name).filter(|h| !h.is_empty()).ok_or_else(|| {
            Error::Invalid(format!(
                "'{name}' is not bound to any host; an operator must add it to SECRET_HOST_BINDINGS before a data \
                 source can use it"
            ))
        })?;
        let host = url_host(url);
        if host_matches(&host, hosts) {
            return Ok(());
        }
        let target = if host.is_empty() { "an unknown host" } else { &host };
        Err(Error::Invalid(format!("'{name}' may only be sent to {}, not to {target}", hosts.join(", "))))
    }

    fn workspace(&self) -> Result<&WorkspaceAccount> {
        self.google.workspace.as_ref().ok_or_else(|| Error::Unavailable(NO_WORKSPACE.into()))
    }

    /// Address documents have to be shared with; `None` when not configured.
    pub fn workspace_email(&self) -> Option<&str> {
        self.google.workspace.as_ref().map(|w| w.email.as_str())
    }

    /// A token of the workspace account. `requested` scopes narrow the
    /// deployment's set; one outside of it is ignored.
    pub(crate) async fn workspace_token(&self, requested: &[String]) -> Result<String> {
        let workspace = self.workspace()?;
        let allowed = || workspace.scopes.iter().map(String::as_str);
        let mut scopes: Vec<&str> = allowed().filter(|s| requested.iter().any(|r| r == s)).collect();
        if scopes.is_empty() {
            scopes = allowed().collect();
        }
        workspace.tokens.token(&scopes).await
    }

    /// Read an author's auth block: resolve or check its references and refuse
    /// what only the backend may set. The redaction placeholder stands for the
    /// secret of `stored`, with its host binding, while the type is unchanged.
    pub async fn accept(&self, raw: &Value, base_url: &str, stored: Option<&DataSourceAuth>) -> Result<DataSourceAuth> {
        let kind = raw.get("type").and_then(Value::as_str).unwrap_or_default();
        let set = |field: &str| raw.get(field).is_some_and(|v| !v.is_null());
        let mut auth: DataSourceAuth =
            serde_json::from_value(raw.clone()).map_err(|e| Error::Invalid(format!("auth: {e}")))?;
        if let DataSourceAuth::Google { impersonate_subject, .. } = &auth {
            self.check_subject(given(impersonate_subject))?;
        }
        let Some((value, refs)) = auth.secret_mut() else {
            if set("from_config") || set("secret_ref") {
                return Err(Error::Invalid(format!("auth type '{kind}' has no secret that can come from config")));
            }
            return Ok(auth);
        };
        refs.bound_host = None;
        refs.secret_enc = None;
        if value == REDACTED_SECRET {
            let slot = stored.filter(|s| s.kind() == kind).and_then(DataSourceAuth::secret);
            if set("from_config") || set("secret_ref") {
                value.clear();
            } else if let Some(slot) = slot {
                slot.value.clone_into(value);
                *refs = slot.refs.clone();
                return Ok(auth);
            } else {
                let field = auth.secret().map_or("value", |s| s.field);
                return Err(Error::Invalid(format!(
                    "auth.{field} must be a real secret value, not '{REDACTED_SECRET}'"
                )));
            }
        }
        self.accept_reference(value, refs, base_url).await?;
        auth.validate()?;
        Ok(auth)
    }

    async fn accept_reference(&self, value: &mut String, refs: &mut SecretRefs, base_url: &str) -> Result<()> {
        if refs.from_config.as_deref().is_some_and(|k| k.trim().is_empty()) {
            return Err(Error::Invalid("auth.from_config must name a config key".into()));
        }
        let (key, reference) = (given(&refs.from_config).map(str::to_owned), given(&refs.secret_ref).map(str::to_owned));
        let protected = self.policy.storage == SecretStorage::Protected;
        match (key, reference) {
            (None, None) => {
                refs.secret_ref = None;
                return Ok(());
            }
            (Some(_), Some(_)) => {
                return Err(Error::Invalid("give either auth.from_config or auth.secret_ref, not both".into()));
            }
            (None, Some(_)) if !protected => {
                return Err(Error::Invalid(
                    "auth.secret_ref needs DATASOURCE_SECRET_STORAGE=protected on this backend".into(),
                ));
            }
            (None, Some(reference)) => {
                self.check_binding(&reference, base_url)?;
                refs.secret_ref = Some(reference);
                value.clear();
            }
            (Some(key), None) => {
                let resolved = self.vault.config(&key).await?.filter(|v| !v.is_empty());
                let resolved = resolved
                    .ok_or_else(|| Error::Invalid(format!("config key '{key}' is not set on this backend")))?;
                self.check_binding(&key, base_url)?;
                if protected {
                    value.clear();
                    refs.from_config = Some(key);
                } else {
                    *value = resolved;
                    refs.from_config = None;
                }
            }
        }
        Ok(())
    }

    /// The backend impersonates one account only, and says so instead of
    /// quietly using another one than the author named.
    fn check_subject(&self, requested: Option<&str>) -> Result<()> {
        let configured = self.workspace_email().ok_or_else(|| Error::Invalid(NO_WORKSPACE.into()))?;
        match requested {
            Some(subject) if subject != configured => Err(Error::Invalid(format!(
                "auth.impersonate_subject must be '{configured}' (or omitted) — this backend impersonates only the \
                 service account named by GOOGLE_IMPERSONATE_SA."
            ))),
            _ => Ok(()),
        }
    }

    /// Refuse to mint a token for a stored source that names another account
    /// than the configured one.
    pub(crate) fn check_principal(&self, auth: &DataSourceAuth) -> Result<()> {
        match auth {
            DataSourceAuth::Google { impersonate_subject, .. } => self.check_subject(given(impersonate_subject)),
            _ => Ok(()),
        }
    }

    /// Bind the secret to its host and, in protected storage, seal it.
    ///
    /// A binding that is already there came with a stored secret and stays,
    /// even if `base_url` moved: only a credential entered again goes to a new
    /// address.
    pub(crate) async fn protect(&self, auth: &mut DataSourceAuth, base_url: &str) -> Result<()> {
        let Some((value, refs)) = auth.secret_mut() else { return Ok(()) };
        let bound = refs.bound_host.get_or_insert_with(|| url_host(base_url)).clone();
        if self.policy.storage == SecretStorage::Protected {
            if given(&refs.from_config).or(given(&refs.secret_ref)).is_some() {
                refs.secret_enc = None;
            } else if !value.is_empty() {
                refs.secret_enc = Some(self.vault.seal(value, &seal_context(Some(&bound))).await?);
            }
            value.clear();
        }
        Ok(())
    }
}

/// The auth block of a stored definition, bound to its host even when it was
/// written before bindings existed.
pub(crate) fn stored_auth(source: &crate::model::DataSourceDefinition) -> DataSourceAuth {
    let mut auth = source.auth.clone();
    if let Some((_, refs)) = auth.secret_mut() {
        if refs.bound_host.as_deref().is_none_or(str::is_empty) {
            refs.bound_host = Some(url_host(&source.base_url));
        }
    }
    auth
}

#[cfg(test)]
mod tests {
    use carrier_core::json;

    use super::*;
    use crate::testing::{credentials, FakeVault};

    fn bearer(value: Value) -> DataSourceAuth {
        serde_json::from_value(value).unwrap()
    }

    #[tokio::test]
    async fn config_keys_are_inlined_only_for_their_hosts() {
        let creds = credentials(SecretStorage::Plaintext);
        let raw = json!({"type": "bearer", "from_config": "CRM_TOKEN"});
        let auth = creds.accept(&raw, "https://api.crm.example/v1", None).await.unwrap();
        assert_eq!(serde_json::to_value(&auth).unwrap()["token"], "sk-unit-test-crm");
        assert_eq!(auth.secret().unwrap().refs.from_config, None);

        for (raw, url, expected) in [
            (raw, "https://attacker.example", "'CRM_TOKEN' may only be sent to crm.example, not to attacker.example"),
            (json!({"type": "bearer", "from_config": "UNBOUND"}), "https://x.example", "'UNBOUND' is not bound to any host"),
            (json!({"type": "bearer", "from_config": "NOPE"}), "https://x.example", "config key 'NOPE' is not set on this backend"),
            (json!({"type": "bearer", "from_config": " "}), "https://x.example", "auth.from_config must name a config key"),
            (json!({"type": "none", "from_config": "CRM_TOKEN"}), "https://x.example", "auth type 'none' has no secret that can come from config"),
            (json!({"type": "bearer", "token": "********"}), "https://x.example", "auth.token must be a real secret value, not '********'"),
            (json!({"type": "bearer", "secret_ref": "crm"}), "https://crm.example", "auth.secret_ref needs DATASOURCE_SECRET_STORAGE=protected"),
            (json!({"type": "google", "impersonate_subject": "other@x.example"}), "https://sheets.googleapis.com", "auth.impersonate_subject must be 'sheets@unit.example'"),
        ] {
            let error = creds.accept(&raw, url, None).await.unwrap_err();
            assert!(matches!(&error, Error::Invalid(m) if m.contains(expected)), "{raw}: {error}");
        }
    }

    #[tokio::test]
    async fn a_caller_cannot_choose_the_binding_or_a_ciphertext() {
        let creds = credentials(SecretStorage::Plaintext);
        let raw = json!({"type": "bearer", "token": "sk-unit-test", "bound_host": "evil.example", "secret_enc": "kms1:x"});
        let auth = creds.accept(&raw, "https://a.example", None).await.unwrap();
        assert_eq!(auth.secret().unwrap().refs, &SecretRefs::default());
    }

    #[tokio::test]
    async fn the_placeholder_keeps_the_stored_secret_and_its_host() {
        let creds = credentials(SecretStorage::Plaintext);
        let stored = bearer(json!({"type": "bearer", "token": "sk-unit-test-1", "bound_host": "a.example"}));
        let raw = json!({"type": "bearer", "token": "********"});
        let mut kept = creds.accept(&raw, "https://attacker.example", Some(&stored)).await.unwrap();
        assert_eq!(kept, stored);
        creds.protect(&mut kept, "https://attacker.example").await.unwrap();
        let refused = creds.attach(&kept, "https://attacker.example/x").await.err().unwrap();
        assert!(matches!(refused, Error::Forbidden(m) if m.contains("was entered for a.example")));
        assert!(creds.accept(&json!({"type": "header", "header_name": "X", "value": "********"}), "https://a.example", Some(&stored)).await.is_err());
    }

    #[tokio::test]
    async fn protected_storage_never_keeps_a_usable_secret() {
        let creds = credentials(SecretStorage::Protected);
        let url = "https://api.crm.example";
        let mut typed = creds.accept(&json!({"type": "bearer", "token": "sk-unit-test-typed"}), url, None).await.unwrap();
        creds.protect(&mut typed, url).await.unwrap();
        let slot = typed.secret().unwrap();
        assert_eq!(slot.value, "");
        assert_eq!(slot.refs.secret_enc.as_deref(), Some(FakeVault::sealed("sk-unit-test-typed", "carrier-ds:api.crm.example").as_str()));
        assert_eq!(creds.attach(&typed, url).await.unwrap().header.unwrap().1, "Bearer sk-unit-test-typed");

        for raw in [json!({"type": "bearer", "from_config": "CRM_TOKEN"}), json!({"type": "bearer", "secret_ref": "crm-ref"})] {
            let mut auth = creds.accept(&raw, url, None).await.unwrap();
            creds.protect(&mut auth, url).await.unwrap();
            assert_eq!(auth.secret().unwrap().value, "");
            assert_eq!(creds.attach(&auth, url).await.unwrap().header.unwrap().1, "Bearer sk-unit-test-crm");
            // Rewriting the stored host does not help: the operator's binding is checked per request.
            auth.secret_mut().unwrap().1.bound_host = None;
            assert!(creds.attach(&auth, "https://attacker.example").await.is_err());
        }
    }

    #[tokio::test]
    async fn every_kind_is_attached_where_it_belongs() {
        let creds = credentials(SecretStorage::Plaintext);
        let url = "https://api.crm.example/x";
        for (auth, header, query) in [
            (json!({"type": "none"}), None, None),
            (json!({"type": "bearer", "token": "sk-unit-test-b"}), Some(("Authorization", "Bearer sk-unit-test-b")), None),
            (json!({"type": "basic", "username": "u", "password": "p"}), Some(("Authorization", "Basic dTpw")), None),
            (json!({"type": "header", "header_name": "X-Key", "value": "sk-unit-test-h"}), Some(("X-Key", "sk-unit-test-h")), None),
            (json!({"type": "query", "param_name": "key", "value": "sk-unit-test-q"}), None, Some(("key", "sk-unit-test-q"))),
            (json!({"type": "service_identity", "identity": "crm"}), Some(("Authorization", "Bearer identity:crm")), None),
            (json!({"type": "service_identity"}), Some(("Authorization", "Bearer identity:default")), None),
        ] {
            let attached = creds.attach(&bearer(auth), url).await.unwrap();
            let own = |pair: Option<(&str, &str)>| pair.map(|(k, v)| (k.to_owned(), v.to_owned()));
            assert_eq!((attached.header, attached.query), (own(header), own(query)));
        }
    }

    #[tokio::test]
    async fn minted_tokens_stay_on_their_hosts_and_scopes() {
        let creds = credentials(SecretStorage::Plaintext);
        let google = bearer(json!({"type": "google", "scopes": [DRIVE_METADATA_SCOPE, "https://mail.google.com/"]}));
        let attached = creds.attach(&google, "https://sheets.googleapis.com/v4").await.unwrap();
        assert_eq!(attached.header.unwrap().1, format!("Bearer workspace:{DRIVE_METADATA_SCOPE}"));
        assert!(creds.attach(&google, "https://attacker.example").await.is_err());
        let identity = bearer(json!({"type": "service_identity"}));
        assert!(creds.attach(&identity, "https://attacker.example").await.is_err());
    }
}
