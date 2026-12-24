use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use carrier_core::ports::SecretSource;
use carrier_core::{Error, Result, Value};
use carrier_net::gcp::GcpClient;
use tokio::time::Instant;

use crate::env::Vars;
use crate::reader::Reader;
use crate::settings::{SecretsBackend, SecretsConfig, Settings, GITHUB_EXTRA_APP};

/// Reads one secret version, `projects/*/secrets/*/versions/*`.
#[async_trait]
pub trait FetchSecret: Send + Sync {
    async fn fetch(&self, version: &str) -> Result<String>;
}

#[async_trait]
impl FetchSecret for GcpClient {
    async fn fetch(&self, version: &str) -> Result<String> {
        self.access_secret(version).await
    }
}

/// Where a secret is in Secret Manager: `<secret>[#<json property>][@<version>]`
/// or a full resource name, optionally with `#<json property>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecretRef {
    pub version: String,
    /// Take this property of a JSON payload.
    pub property: Option<String>,
}

impl SecretRef {
    pub fn parse(reference: &str, project: Option<&str>) -> Result<Self> {
        let mut name = reference.trim();
        let mut version = "latest";
        let full = name.starts_with("projects/");
        if let Some((rest, v)) = name.rsplit_once('@').filter(|_| !full) {
            name = rest;
            version = if v.trim().is_empty() { version } else { v.trim() };
        }
        let (name, property) = match name.split_once('#') {
            Some((name, property)) => (name, Some(property.trim().to_owned()).filter(|p| !p.is_empty())),
            None => (name, None),
        };
        let name = name.trim();
        let version = match (full, project) {
            (true, _) if name.contains("/versions/") => name.to_owned(),
            (true, _) => format!("{name}/versions/latest"),
            (false, Some(project)) => format!("projects/{project}/secrets/{name}/versions/{version}"),
            (false, None) => {
                return Err(Error::Invalid(format!(
                    "secret reference '{name}' needs SECRETS_GSM_PROJECT (or GOOGLE_CLOUD_PROJECT)"
                )));
            }
        };
        Ok(Self { version, property })
    }

    async fn read(&self, fetcher: &dyn FetchSecret) -> Result<String> {
        let payload = fetcher.fetch(&self.version).await?;
        let Some(property) = &self.property else { return Ok(payload.trim().to_owned()) };
        let document: Value = serde_json::from_str(&payload).unwrap_or_default();
        match document.get(property) {
            Some(Value::String(text)) => Ok(text.trim().to_owned()),
            Some(other) => Ok(other.to_string()),
            None => Err(Error::Unavailable(format!("the secret has no JSON property '{property}'"))),
        }
    }
}

/// Names that hold carrier's own access keys and signing material, or
/// credentials only a built-in integration may use. Never handed to an agent,
/// a data source or a step, whatever refers to them.
const CARRIER_ONLY: [&str; 26] = [
    "WEBHOOK_SECRET",
    "SLACK_BOT_TOKEN",
    "SLACK_SIGNING_SECRET",
    "OPENHANDS_API_KEY",
    "DOCKER_REGISTRY_PASSWORD",
    "DOCKER_REGISTRY_USERNAME",
    "GBRAIN_API_KEY",
    "GBRAIN_TEAMS",
    "GBRAIN_CLIENT_SECRET",
    "GBRAIN_WAKE_SECRET",
    "SENTRY_AUTH_TOKEN",
    "SENTRY_CLIENT_SECRET",
    "SENTRY_DSN",
    "GITHUB_APP_PRIVATE_KEY",
    "GITHUB_APP_WEBHOOK_SECRET",
    "GITHUB_APP_CLIENT_SECRET",
    "MANAGEMENT_MCP_API_KEY",
    "MCP_DATASOURCES_API_KEY",
    "INTEGRATION_SECRET_LOCAL_KEY",
    "DATASOURCE_GRANT_SIGNING_KEY",
    "BRAIN_GRANT_SIGNING_KEY",
    "CALLBACK_GRANT_SIGNING_KEY",
    "AGENT_GRANT_SIGNING_KEY",
    "SERVICE_AUTH_PRIVATE_KEY",
    "SERVICE_AUTH_CLIENT_SECRET",
    "GOOGLE_APPLICATION_CREDENTIALS_JSON",
];

const CREDENTIAL_SUFFIXES: [&str; 5] = ["_API_KEY", "_TOKEN", "_SECRET", "_JSON", "_CREDENTIALS"];

/// Names made from what a deployment calls its extra GitHub Apps. In any case,
/// as they are read.
fn is_of_extra_app(name: &str) -> bool {
    name.to_uppercase().starts_with(GITHUB_EXTRA_APP)
}

fn is_forwardable(name: &str) -> bool {
    let credential = CREDENTIAL_SUFFIXES.iter().any(|s| name.ends_with(s));
    credential && !CARRIER_ONLY.contains(&name) && !is_of_extra_app(name)
}

/// Configuration values by name: from the environment, or, for the names in
/// `SECRET_REFS` with `SECRETS_SOURCE=gsm`, from Secret Manager at time of use.
///
/// Values read from Secret Manager stay in memory for `SECRETS_CACHE_TTL_SECONDS`
/// and are made known to the secret masker.
pub struct Secrets {
    vars: Vars,
    refs: BTreeMap<String, SecretRef>,
    project: Option<String>,
    ttl: Duration,
    fetcher: Arc<dyn FetchSecret>,
    /// By secret reference; the instant is when to read again.
    cache: Mutex<BTreeMap<String, (String, Instant)>>,
}

impl std::fmt::Debug for Secrets {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Secrets").field("managed", &self.refs.keys()).finish_non_exhaustive()
    }
}

impl Secrets {
    /// `fetcher` is only called for names in `SECRET_REFS`.
    pub fn new(vars: Vars, fetcher: Arc<dyn FetchSecret>) -> Result<Self> {
        let mut reader = Reader::new(&vars);
        let config = SecretsConfig::read(&mut reader);
        let mut problems = reader.problems;
        let project = config.project.or(config.google_cloud_project);
        let mut refs = BTreeMap::new();
        if config.source == SecretsBackend::Gsm {
            for (name, reference) in config.refs.iter().filter(|(_, r)| !r.trim().is_empty()) {
                match SecretRef::parse(reference, project.as_deref()) {
                    Ok(parsed) => drop(refs.insert(name.clone(), parsed)),
                    Err(e) => problems.push(format!("SECRET_REFS: {name}: {e}")),
                }
            }
        }
        if !problems.is_empty() {
            return Err(crate::settings::invalid(&problems));
        }
        Ok(Self { vars, refs, project, ttl: config.cache_ttl, fetcher, cache: Mutex::default() })
    }

    /// Parse the settings, with managed secrets in place. One that cannot be
    /// read counts as unset, never as the value still in the environment;
    /// without `MONGODB_URI` startup fails.
    pub async fn settings(&self) -> Result<Settings> {
        let mut vars = self.vars.clone();
        for name in self.refs.keys() {
            vars.remove(name);
            match self.get(name).await {
                Ok(value) => drop(value.and_then(|v| vars.insert(name.clone(), v))),
                Err(e) if name == "MONGODB_URI" => return Err(e),
                // Logged by `get`.
                Err(_) => {}
            }
        }
        Settings::from_vars(vars)
    }

    /// Names an agent, tool or data source may be given the value of: those
    /// that look like credentials and are not carrier's own.
    pub fn forwardable_names(&self) -> Vec<String> {
        let set = self.vars.iter().filter(|(_, v)| !v.is_empty()).map(|(k, _)| k);
        let mut names: Vec<_> = set.chain(self.refs.keys()).filter(|n| is_forwardable(n)).cloned().collect();
        names.sort_unstable();
        names.dedup();
        names
    }

    pub fn is_forwardable(&self, name: &str) -> bool {
        is_forwardable(name) && (self.refs.contains_key(name) || self.vars.get(name).is_some_and(|v| !v.is_empty()))
    }

    /// Read a Secret Manager reference that is not a configuration name (a
    /// data source's `secret_ref`), through the same cache.
    pub async fn read_reference(&self, reference: &str) -> Result<String> {
        let parsed = SecretRef::parse(reference, self.project.as_deref())?;
        self.read(&parsed, reference).await
    }

    /// Served from the cache while fresh. When the refresh fails the old value
    /// is kept: an outage of Secret Manager must not stop running workflows.
    async fn read(&self, reference: &SecretRef, shown: &str) -> Result<String> {
        let key = format!("{}#{}", reference.version, reference.property.as_deref().unwrap_or_default());
        let cached = self.cache.lock().unwrap_or_else(PoisonError::into_inner).get(&key).cloned();
        if let Some((value, _)) = cached.as_ref().filter(|(_, until)| Instant::now() < *until) {
            return Ok(value.clone());
        }
        match (reference.read(&*self.fetcher).await, cached) {
            (Ok(value), _) => {
                carrier_net::mask::masker().add(&value);
                let entry = (value.clone(), Instant::now() + self.ttl);
                self.cache.lock().unwrap_or_else(PoisonError::into_inner).insert(key, entry);
                Ok(value)
            }
            (Err(e), Some((stale, _))) => {
                tracing::warn!("secret {shown}: refresh failed ({e}); keeping the cached value");
                Ok(stale)
            }
            (Err(e), None) => {
                tracing::error!("secret {shown}: cannot be read from Secret Manager ({e})");
                Err(Error::Unavailable(format!("{shown} cannot be read from Secret Manager")))
            }
        }
    }
}

#[async_trait]
impl SecretSource for Secrets {
    async fn get(&self, name: &str) -> Result<Option<String>> {
        match self.refs.get(name) {
            Some(reference) => self.read(reference, name).await.map(|v| Some(v).filter(|v| !v.is_empty())),
            None => Ok(self.vars.get(name).filter(|v| !v.is_empty()).cloned()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Fake {
        values: Mutex<BTreeMap<String, String>>,
        calls: Mutex<u32>,
    }

    impl Fake {
        fn set(&self, name: &str, value: &str) {
            self.values.lock().unwrap().insert(format!("projects/p/secrets/{name}/versions/latest"), value.into());
        }
    }

    #[async_trait]
    impl FetchSecret for Fake {
        async fn fetch(&self, version: &str) -> Result<String> {
            *self.calls.lock().unwrap() += 1;
            self.values.lock().unwrap().get(version).cloned().ok_or(Error::Upstream("HTTP 403".into()))
        }
    }

    fn secrets(refs: &str, extra: &[(&str, &str)]) -> (Secrets, Arc<Fake>) {
        let fake = Arc::new(Fake::default());
        let base = [
            ("SECRETS_SOURCE", "gsm"),
            ("SECRET_REFS", refs),
            ("SECRETS_GSM_PROJECT", "p"),
            ("SECRETS_CACHE_TTL_SECONDS", "60"),
        ];
        let vars = base.iter().chain(extra).map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect();
        (Secrets::new(vars, Arc::clone(&fake) as _).unwrap(), fake)
    }

    #[test]
    fn parses_references() {
        for (text, version, property) in [
            ("s", "projects/p/secrets/s/versions/latest", None),
            ("s#key@3", "projects/p/secrets/s/versions/3", Some("key")),
            ("s@3", "projects/p/secrets/s/versions/3", None),
            ("projects/x/secrets/y", "projects/x/secrets/y/versions/latest", None),
            ("projects/x/secrets/y/versions/2#k", "projects/x/secrets/y/versions/2", Some("k")),
        ] {
            let parsed = SecretRef::parse(text, Some("p")).unwrap();
            assert_eq!((parsed.version.as_str(), parsed.property.as_deref()), (version, property), "{text}");
        }
        assert!(SecretRef::parse("s", None).is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn caches_refreshes_and_survives_an_outage() {
        let (secrets, fake) = secrets(r#"{"TOKEN": "tok"}"#, &[]);
        fake.set("tok", "v1\n");
        for _ in 0..2 {
            assert_eq!(secrets.get("TOKEN").await.unwrap().as_deref(), Some("v1"));
        }
        assert_eq!(*fake.calls.lock().unwrap(), 1);
        fake.set("tok", "v2");
        tokio::time::advance(Duration::from_secs(61)).await;
        assert_eq!(secrets.get("TOKEN").await.unwrap().as_deref(), Some("v2"));
        fake.values.lock().unwrap().clear();
        tokio::time::advance(Duration::from_secs(61)).await;
        assert_eq!(secrets.get("TOKEN").await.unwrap().as_deref(), Some("v2"));
    }

    #[tokio::test]
    async fn reads_json_properties_and_reports_missing_ones() {
        let (secrets, fake) = secrets(r#"{"PK": "sa#key", "BAD": "sa#nope", "GONE": "none"}"#, &[]);
        fake.set("sa", r#"{"key": "PEM", "keyId": "k1"}"#);
        assert_eq!(secrets.get("PK").await.unwrap().as_deref(), Some("PEM"));
        assert_eq!(secrets.read_reference("sa#keyId").await.unwrap(), "k1");
        for name in ["BAD", "GONE"] {
            let error = secrets.get(name).await.unwrap_err();
            assert_eq!(error, Error::Unavailable(format!("{name} cannot be read from Secret Manager")));
        }
    }

    #[tokio::test]
    async fn a_managed_name_never_falls_back_to_the_environment() {
        let vars = &[("SLACK_BOT_TOKEN", "stale-env-value"), ("JIRA_URL", "https://j")];
        let (secrets, fake) = secrets(r#"{"SLACK_BOT_TOKEN": "slack"}"#, vars);
        assert!(secrets.get("SLACK_BOT_TOKEN").await.is_err());
        assert!(secrets.settings().await.unwrap().slack.bot_token.is_none());
        fake.set("slack", "from-gsm");
        assert_eq!(secrets.settings().await.unwrap().slack.bot_token.unwrap().expose(), "from-gsm");
        assert_eq!(secrets.get("JIRA_URL").await.unwrap().as_deref(), Some("https://j"));
    }

    #[tokio::test]
    async fn startup_needs_a_managed_database_uri() {
        let (secrets, fake) = secrets(r#"{"MONGODB_URI": "mongo"}"#, &[]);
        assert!(secrets.settings().await.is_err());
        fake.set("mongo", "mongodb://u:pw@h/db");
        assert_eq!(secrets.settings().await.unwrap().mongodb.uri.expose(), "mongodb://u:pw@h/db");
    }

    #[tokio::test]
    async fn references_are_ignored_without_gsm() {
        let vars = [("A_TOKEN", "fromenv"), ("SECRET_REFS", r#"{"A_TOKEN": "a"}"#)];
        let vars = vars.map(|(k, v)| (k.to_owned(), v.to_owned())).into();
        let secrets = Secrets::new(vars, Arc::new(Fake::default())).unwrap();
        assert_eq!(secrets.get("A_TOKEN").await.unwrap().as_deref(), Some("fromenv"));
    }

    #[test]
    fn forwards_credentials_but_never_carriers_own() {
        let vars = &[("JIRA_API_TOKEN", "x"), ("MANAGEMENT_MCP_API_KEY", "x"), ("JIRA_URL", "x"), ("EMPTY_TOKEN", "")];
        let (secrets, _) = secrets(r#"{"HUB_TOKEN": "h", "GBRAIN_API_KEY": "g"}"#, vars);
        assert_eq!(secrets.forwardable_names(), ["HUB_TOKEN", "JIRA_API_TOKEN"]);
        assert!(secrets.is_forwardable("HUB_TOKEN") && !secrets.is_forwardable("GBRAIN_API_KEY"));
    }

    #[test]
    fn keys_of_extra_github_apps_are_never_forwarded() {
        let names = ["GITHUB_EXTRA_APP_ANY_NAME_PRIVATE_KEY", "GITHUB_EXTRA_APP_X_SECRET", "github_extra_app_x_TOKEN"];
        let (secrets, _) = secrets(r#"{"GITHUB_EXTRA_APP_Y_TOKEN": "y"}"#, &names.map(|name| (name, "x")));
        assert!(secrets.forwardable_names().is_empty());
        // Templates and logs go by the name alone.
        assert!(carrier_net::mask::is_secret_name(names[0]));
    }
}
