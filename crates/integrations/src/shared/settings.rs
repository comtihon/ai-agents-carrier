//! Settings of an integration: the deployment's, or an override stored from the
//! UI.
//!
//! A stored document replaces the deployment's configuration whole; deleting it
//! reverts to the deployment's. An override that cannot be used never falls back
//! silently. Deployment secrets are never copied into a stored document, so a
//! first override has to enter them again.

use std::collections::BTreeMap;
use std::sync::Arc;

use carrier_core::model::Document;
use carrier_core::ports::{Repository, Versioned};
use carrier_core::{json, Error, Object, Result, Value};
use carrier_net::HttpClient;
use chrono::{DateTime, Utc};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use url::Url;

use super::http::Status;
use super::secrets::{SecretCodec, SecretInput, SecretKind, StoredSecret, Vault};

/// How long resolved settings are used before they are read again.
pub const CONFIG_TTL: std::time::Duration = std::time::Duration::from_secs(60);
/// How long the result of a connection test is shown.
pub const STATUS_TTL: std::time::Duration = std::time::Duration::from_secs(30);

/// How often a change is tried again when others write at the same time.
const ATTEMPTS: usize = 8;

/// One document of the `integrations` collection. Secrets are only ever
/// [`StoredSecret`]s.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IntegrationDoc {
    /// `sentry`, `github`, `github_policy`, `gbrain`, `gbrain:team:<id>`.
    #[serde(alias = "_id")]
    pub id: String,
    /// Who saved it.
    #[serde(default)]
    pub updated_by: Option<String>,
    /// When it was saved.
    #[serde(default)]
    pub updated_at: Option<DateTime<Utc>>,
    /// The integration's own fields.
    #[serde(flatten)]
    pub fields: Object,
}

impl Document for IntegrationDoc {
    const COLLECTION: &'static str = "integrations";
    const KIND: &'static str = "integration settings";
    fn id(&self) -> &str {
        &self.id
    }
}

impl IntegrationDoc {
    /// A plain field as trimmed text.
    pub fn text(&self, field: &str) -> String {
        self.fields.get(field).map(super::json::text).unwrap_or_default().trim().to_owned()
    }

    /// A stored secret; the empty one when unset.
    pub fn secret(&self, field: &str) -> StoredSecret {
        self.fields.get(field).and_then(|v| StoredSecret::deserialize(v).ok()).unwrap_or_default()
    }

    /// The fields as a typed value.
    pub fn parse<T: DeserializeOwned>(&self) -> serde_json::Result<T> {
        T::deserialize(Value::Object(self.fields.clone()))
    }
}

/// Where the settings in effect come from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    /// The deployment.
    Env,
    /// The override saved in the UI.
    Ui,
}

/// HTTP clients by who chose the URL.
#[derive(Clone)]
pub struct Clients {
    /// For addresses set by the deployment.
    pub trusted: HttpClient,
    /// For everything else: refuses internal hosts.
    pub guarded: HttpClient,
}

impl Clients {
    /// The client for an address from `source`.
    pub fn of(&self, source: Source) -> &HttpClient {
        match source {
            Source::Env => &self.trusted,
            Source::Ui => &self.guarded,
        }
    }
}

/// Access to one integration's stored override.
#[derive(Clone)]
pub struct Overrides {
    id: String,
    store: Option<Arc<dyn Repository<IntegrationDoc>>>,
    codec: SecretCodec,
}

/// A change to one secret field.
pub struct SecretEdit<'a> {
    /// The field.
    pub field: &'static str,
    /// The new value; `None` keeps the stored one.
    pub input: Option<&'a SecretInput>,
    /// Whether the deployment sets this secret.
    pub deployed: bool,
}

impl Overrides {
    /// `store: None` means settings cannot be changed on this carrier.
    pub fn new(id: impl Into<String>, store: Option<Arc<dyn Repository<IntegrationDoc>>>, vault: Vault) -> Self {
        let id = id.into();
        Self { codec: SecretCodec::new(id.clone(), vault), id, store }
    }

    /// Protects this integration's secrets.
    pub fn codec(&self) -> &SecretCodec {
        &self.codec
    }

    /// Where it is noted that the whole integration is turned off: one note
    /// for all of its settings, e.g. those of every team.
    fn switch(&self) -> String {
        let family = self.id.split([':', '_']).next().unwrap_or(&self.id);
        format!("off:{family}")
    }

    /// Whether an administrator turned the integration off. Its settings stay,
    /// and it is as if there were none.
    pub async fn is_off(&self) -> Result<bool> {
        match &self.store {
            Some(store) => Ok(store.get(&self.switch()).await?.is_some()),
            None => Ok(false),
        }
    }

    /// Turn the integration on or off. Settings that were read before have to
    /// be forgotten; other replicas do so within [`CONFIG_TTL`].
    pub async fn turn(&self, on: bool, actor: Option<&str>) -> Result<()> {
        let (store, id) = (self.require_store()?, self.switch());
        if on {
            store.delete(&id).await?;
        } else {
            store.put(&IntegrationDoc { id, ..self.doc(Object::new(), actor) }).await?;
        }
        tracing::info!(integration = self.id, on, actor = actor.unwrap_or("?"), "integration switched");
        Ok(())
    }

    /// Why there are no settings to work with. `what` starts the sentence.
    pub async fn missing(&self, what: &str) -> Error {
        Error::Conflict(match self.is_off().await {
            Ok(true) => format!("{what} is turned off on this carrier"),
            _ => format!("{what} is not configured on this carrier"),
        })
    }

    /// Whether settings can be saved.
    pub fn editable(&self) -> bool {
        self.store.is_some()
    }

    /// The stored document.
    pub async fn load(&self) -> Result<Option<IntegrationDoc>> {
        match &self.store {
            Some(store) => store.get(&self.id).await,
            None => Ok(None),
        }
    }

    /// [`Error::Unavailable`] when nothing can be saved; ask before working.
    pub fn require_store(&self) -> Result<&Arc<dyn Repository<IntegrationDoc>>> {
        self.store.as_ref().ok_or_else(|| Error::Unavailable("no settings store on this carrier".into()))
    }

    fn doc(&self, fields: Object, actor: Option<&str>) -> IntegrationDoc {
        IntegrationDoc {
            id: self.id.clone(),
            updated_by: actor.map(str::to_owned),
            updated_at: Some(Utc::now()),
            fields,
        }
    }

    fn log_stored(&self, actor: Option<&str>) {
        tracing::info!(integration = self.id, actor = actor.unwrap_or("?"), "integration settings stored");
    }

    /// Replace the stored document.
    pub async fn save(&self, fields: Object, actor: Option<&str>) -> Result<()> {
        self.require_store()?.put(&self.doc(fields, actor)).await?;
        self.log_stored(actor);
        Ok(())
    }

    /// Replace the stored document with what `change` makes of it, `None`:
    /// leave it. When somebody else wrote in between, `change` is asked again
    /// about what they wrote, so that no change is lost.
    pub async fn change(
        &self,
        actor: Option<&str>,
        change: impl Fn(Option<&IntegrationDoc>) -> Result<Option<Object>> + Send + Sync,
    ) -> Result<()> {
        let store = self.require_store()?;
        for _ in 0..ATTEMPTS {
            let stored = store.get_versioned(&self.id).await?;
            let Some(fields) = change(stored.as_ref().map(|s| &s.item))? else { return Ok(()) };
            let doc = self.doc(fields, actor);
            let written = match stored {
                Some(Versioned { version, .. }) => store.replace_version(&doc, &version).await?,
                None => match store.insert(&doc).await {
                    Ok(()) => true,
                    Err(Error::Conflict(_)) => false,
                    Err(error) => return Err(error),
                },
            };
            if written {
                self.log_stored(actor);
                return Ok(());
            }
        }
        Err(Error::Conflict("the settings are being changed by others; try again".into()))
    }

    /// Remove the override: the deployment's settings apply again.
    pub async fn delete(&self) -> Result<()> {
        match &self.store {
            Some(store) => store.delete(&self.id).await.map(drop),
            None => Ok(()),
        }
    }

    /// Put the secrets of an update into `fields`. Secrets left out are kept,
    /// unless the host they are bound to changed (`old_url` → `url`) or they
    /// are the deployment's.
    pub async fn merge_secrets(
        &self,
        fields: &mut Object,
        edits: &[SecretEdit<'_>],
        current: Option<&IntegrationDoc>,
        (old_url, url): (&str, &str),
    ) -> Result<()> {
        use carrier_net::binding::url_host;
        let host_changed = current.is_some() && url_host(old_url) != url_host(url);
        for edit in edits {
            let label = edit.field.replace('_', " ");
            let secret = match (edit.input, current.map(|doc| doc.secret(edit.field))) {
                (Some(input), _) => self.codec.protect(edit.field, input, url).await?,
                (None, None) if edit.deployed => {
                    return Err(Error::Invalid(format!(
                        "overriding the deployment configuration: enter the {label} too (deployment secrets are \
                         never copied into the stored settings)"
                    )));
                }
                (None, None) => None,
                (None, Some(stored)) => match stored.kind() {
                    Some(SecretKind::Encrypted) if host_changed => {
                        return Err(Error::Invalid(format!(
                            "the host changed: re-enter the {label} (its stored ciphertext is bound to the old host)"
                        )));
                    }
                    Some(SecretKind::SecretRef) => {
                        self.codec.check_binding(&stored.secret_ref, url)?;
                        Some(stored)
                    }
                    Some(_) => Some(stored),
                    None => None,
                },
            };
            if let Some(secret) = secret {
                fields.insert(edit.field.to_owned(), json!(secret));
            }
        }
        Ok(())
    }

    /// The part of a settings page that is the same for every integration.
    /// `deployed` lists the secrets the deployment sets, if it sets anything.
    pub fn view<T: Serialize>(
        &self,
        doc: Option<&IntegrationDoc>,
        deployed: Option<&[&'static str]>,
        secrets: &[&'static str],
        fields: T,
        status: Status,
    ) -> SettingsView<T> {
        let source = if doc.is_some() { Some(Source::Ui) } else { deployed.map(|_| Source::Env) };
        let mut kinds = BTreeMap::new();
        for field in secrets {
            let stored = doc.map(|d| d.secret(field));
            let kind = match &stored {
                Some(stored) => stored.kind(),
                None => deployed.filter(|d| d.contains(field)).map(|_| SecretKind::Deployment),
            };
            let reference = stored.map(|s| s.secret_ref).filter(|r| !r.is_empty());
            kinds.insert((*field).to_owned(), json!(kind));
            kinds.insert(format!("{field}_ref"), json!(reference));
        }
        SettingsView {
            configured: source.is_some(),
            source,
            env_configured: deployed.is_some(),
            editable: self.editable(),
            fields,
            secrets: kinds,
            kms_available: self.codec.can_encrypt(),
            updated_by: doc.and_then(|d| d.updated_by.clone()),
            updated_at: doc.and_then(|d| d.updated_at).map(|t| t.to_rfc3339()),
            status,
        }
    }
}

/// A settings page: what is in effect and where it comes from. Secrets appear
/// only as how they are held.
#[derive(Debug, Clone, Serialize)]
pub struct SettingsView<T> {
    /// Whether anything is set up.
    pub configured: bool,
    /// Where the settings in effect come from.
    pub source: Option<Source>,
    /// Whether removing the override reverts to deployment settings.
    pub env_configured: bool,
    /// Whether settings can be saved.
    pub editable: bool,
    /// The integration's own fields.
    #[serde(flatten)]
    pub fields: T,
    /// `<field>`: a [`SecretKind`] or null; `<field>_ref`: the reference.
    #[serde(flatten)]
    pub secrets: BTreeMap<String, Value>,
    /// Whether typed-in secrets can be stored.
    pub kms_available: bool,
    /// Who saved the override.
    pub updated_by: Option<String>,
    /// When, RFC 3339.
    pub updated_at: Option<String>,
    /// Result of the connection test.
    #[serde(flatten)]
    pub status: Status,
}

impl<T> SettingsView<T> {
    /// The same page with other fields.
    pub fn with_fields<U>(self, fields: U) -> SettingsView<U> {
        SettingsView {
            configured: self.configured,
            source: self.source,
            env_configured: self.env_configured,
            editable: self.editable,
            fields,
            secrets: self.secrets,
            kms_available: self.kms_available,
            updated_by: self.updated_by,
            updated_at: self.updated_at,
            status: self.status,
        }
    }
}

/// Parse a base URL: `https`, no credentials, query or fragment, no trailing
/// slash. `what` starts the error text.
pub fn https_base(what: &str, url: &str) -> Result<String> {
    let text = url.trim().trim_end_matches('/');
    let parsed = Url::parse(text).map_err(|_| Error::Invalid(format!("{what} is not a valid URL")))?;
    if !(parsed.scheme() == "https" || is_test_server(&parsed)) || parsed.host_str().is_none() {
        return Err(Error::Invalid(format!("{what} must be an https:// URL")));
    }
    if has_extras(&parsed) {
        return Err(Error::Invalid(format!("{what} must not carry credentials, a query or a fragment")));
    }
    Ok(text.to_owned())
}

/// Whether a URL holds more than an address: credentials, query or fragment.
pub fn has_extras(url: &Url) -> bool {
    !url.username().is_empty() || url.password().is_some() || url.query().is_some() || url.fragment().is_some()
}

/// Mock servers of tests speak plain HTTP on loopback.
fn is_test_server(url: &Url) -> bool {
    cfg!(any(test, feature = "test-upstreams")) && url.host_str() == Some("127.0.0.1")
}
