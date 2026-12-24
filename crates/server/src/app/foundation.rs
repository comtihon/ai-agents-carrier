use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use carrier_auth::identity::{KubernetesApi, PodVerifier};
use carrier_auth::oidc::{OidcConfig, TokenValidator};
use carrier_auth::sealing::Sealer;
use carrier_config::settings::{StreamBackend, WorkflowBackend};
use carrier_config::{environment, Secrets, Settings};
use carrier_core::model::WorkflowDefinition;
use carrier_core::ports::{BlobStore, Repository, StreamRetention};
use carrier_core::{Error, Result};
use carrier_net::gcp::{AccessTokens, AdcConfig, AdcTokens, GcpClient};
use carrier_net::mask::masker;
use carrier_net::{EgressPolicy, HttpClient, HttpOptions};
use carrier_store::blob::{DirectoryBlobStore, GcsBlobStore, GcsConfig, GcsUrlSigner};
use carrier_store::memory::MemoryBlobStore;
use carrier_store::{Store, WorkflowFiles};

use super::reporting;
use super::vault::Vault;

/// Carrier's own Google identity (Application Default Credentials).
#[derive(Clone)]
pub struct Google {
    pub tokens: Arc<dyn AccessTokens>,
    /// Secret Manager and KMS.
    pub client: GcpClient,
    /// Where the credentials come from, for what signs with them.
    pub adc: AdcConfig,
}

/// The configuration and the connections of a process, before any service.
/// Tests replace what would leave the machine.
pub struct Foundation {
    pub settings: Settings,
    pub secrets: Arc<Secrets>,
    pub store: Store,
    pub workflows: Arc<dyn Repository<WorkflowDefinition>>,
    pub blobs: Arc<dyn BlobStore>,
    pub http: HttpClient,
    pub trusted: HttpClient,
    pub google: Option<Google>,
    /// `None`: authentication is off.
    pub tokens: Option<TokenValidator>,
    /// `None` outside Kubernetes, or when agents prove nothing.
    pub pods: Option<Arc<PodVerifier>>,
    pub login_script: Option<String>,
    /// The program login scripts run in, see [`carrier_auth::login::LoginConfig`].
    /// `None`: in this process.
    pub login_worker: Option<PathBuf>,
    /// A key for `/mcp/datasources` was declared but is blank or could not be
    /// read. The settings show that as no key, which could open the endpoint.
    pub datasources_key_unusable: bool,
}

fn variable(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

fn datasources_key_unusable(vars: &carrier_config::Vars, settings: &Settings) -> bool {
    const KEY: &str = "MCP_DATASOURCES_API_KEY";
    let declared = vars.iter().any(|(name, value)| {
        name.eq_ignore_ascii_case(KEY) || name.eq_ignore_ascii_case("SECRET_REFS") && value.contains(KEY)
    });
    declared && settings.mcp.datasources_api_key.is_none()
}

/// How long stored data is kept.
pub(super) fn retention(settings: &Settings) -> StreamRetention {
    StreamRetention { ordinary: settings.streams.ttl, pinned: settings.streams.artifact_ttl }
}

impl Foundation {
    /// Read the environment and connect to what it names. `dotenv`: a file
    /// whose values the environment overrides. The `main` of the program must
    /// begin with [`carrier_auth::login::serve_login_script_worker`].
    pub async fn from_environment(dotenv: &Path) -> Result<Self> {
        let vars = environment(dotenv)?;
        masker().load_env(vars.iter().map(|(name, value)| (name.as_str(), value.as_str())));
        let trusted = HttpClient::trusted(HttpOptions::default())?;
        let adc = AdcConfig::from_lookup(|name| vars.get(name).cloned().or_else(|| variable(name)));
        let tokens: Arc<dyn AccessTokens> = Arc::new(AdcTokens::new(trusted.clone(), adc.clone()));
        let client = GcpClient::new(trusted.clone(), Arc::clone(&tokens));
        let secrets = Arc::new(Secrets::new(vars.clone(), Arc::new(client.clone()))?);
        let settings = secrets.settings().await?;
        for warning in &settings.warnings {
            tracing::warn!("{warning}");
        }
        reporting::install(&settings.error_reporting);
        allow_template_env(&settings, &vars);
        let uri = settings.mongodb_uri()?;
        let store = Store::mongo(uri.expose(), &settings.mongodb.database).await?;
        let store = store.with_unowned_grace(settings.run_ownership.unowned_grace);
        Ok(Self {
            workflows: workflows(&settings, &store),
            blobs: blobs(&settings, &adc, &tokens).await?,
            store,
            http: HttpClient::new(egress(&settings))?,
            tokens: validator(&settings, &trusted)?,
            pods: pods(&settings).await?,
            login_script: login_script(&settings).await?,
            datasources_key_unusable: datasources_key_unusable(&vars, &settings),
            login_worker: Some(std::env::current_exe().map_err(Error::internal)?),
            google: Some(Google { tokens, client, adc }),
            trusted,
            secrets,
            settings,
        })
    }

    /// Everything in memory and nobody to authenticate. For tests.
    pub fn memory(vars: &[(&str, &str)]) -> Result<Self> {
        let vars = vars.iter().map(|(name, value)| ((*name).to_owned(), (*value).to_owned()));
        let vars: carrier_config::Vars = vars.collect();
        let settings = Settings::from_vars(vars.clone())?;
        let trusted = HttpClient::trusted(HttpOptions::default())?;
        let tokens: Arc<dyn AccessTokens> = Arc::new(AdcTokens::new(trusted.clone(), AdcConfig::from_lookup(|_| None)));
        let secrets = Secrets::new(vars.clone(), Arc::new(GcpClient::new(trusted.clone(), tokens)))?;
        let store = Store::memory().with_unowned_grace(settings.run_ownership.unowned_grace);
        Ok(Self {
            secrets: Arc::new(secrets),
            workflows: store.repository(),
            blobs: Arc::new(MemoryBlobStore::default()),
            http: HttpClient::new(egress(&settings))?,
            store,
            trusted,
            google: None,
            tokens: None,
            pods: None,
            login_script: None,
            datasources_key_unusable: datasources_key_unusable(&vars, &settings),
            login_worker: None,
            settings,
        })
    }

    pub(super) fn vault(&self) -> Vault {
        let key = self.settings.datasources.secret_kms_key.as_deref();
        let sealer = self.google.as_ref().zip(key).map(|(google, key)| Sealer::new(google.client.clone(), key));
        Vault::new(Arc::clone(&self.secrets), sealer)
    }
}

/// Not for [`Foundation::memory`]: it holds for the whole process.
fn allow_template_env(settings: &Settings, vars: &carrier_config::Vars) {
    let env = settings.template_env(vars);
    for name in &env.refused {
        tracing::warn!("TEMPLATE_ENV_ALLOWLIST: {name} looks like a secret and stays hidden from templates");
    }
    carrier_expr::allow_env(env.allowed);
}

fn egress(settings: &Settings) -> EgressPolicy {
    EgressPolicy { allowed_internal_hosts: settings.datasources.egress_allowed_internal_hosts.clone() }
}

fn workflows(settings: &Settings, store: &Store) -> Arc<dyn Repository<WorkflowDefinition>> {
    match settings.mongodb.backend {
        WorkflowBackend::MongoDb => store.repository(),
        WorkflowBackend::LocalFiles => Arc::new(WorkflowFiles::new(&settings.app.graph_definitions_path, false)),
    }
}

async fn blobs(settings: &Settings, adc: &AdcConfig, tokens: &Arc<dyn AccessTokens>) -> Result<Arc<dyn BlobStore>> {
    let streams = &settings.streams;
    if streams.backend == StreamBackend::Local {
        let store = DirectoryBlobStore::new(&streams.dir).with_open_pins_kept_for(streams.artifact_ttl);
        return Ok(Arc::new(store));
    }
    let bucket = streams.gcs_bucket.clone().unwrap_or_default();
    let http = HttpClient::trusted(HttpOptions { timeout: None, ..HttpOptions::default() })?;
    let store = GcsBlobStore::new(http.clone(), Arc::clone(tokens), GcsConfig::new(bucket, &streams.gcs_prefix))?;
    let store = store.with_open_pins_kept_for(streams.artifact_ttl);
    let signer = GcsUrlSigner::discover(http, Arc::clone(tokens), adc).await?;
    let store = match signer {
        Some(signer) => store.with_url_signer(signer),
        None => store,
    };
    // Reported, not fatal, and not waited for: the port must open before a
    // liveness probe gives up.
    let (probe, patience) = (store.clone(), streams.ready_timeout.max(Duration::from_secs(1)));
    tokio::spawn(async move {
        match tokio::time::timeout(patience, probe.check_ready()).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => tracing::error!(%error, "the stream store is not ready"),
            Err(_) => tracing::error!("the stream store did not answer within {patience:?}"),
        }
    });
    Ok(Arc::new(store))
}

fn validator(settings: &Settings, trusted: &HttpClient) -> Result<Option<TokenValidator>> {
    let oauth = &settings.oauth;
    if !oauth.enabled {
        return Ok(None);
    }
    let config = OidcConfig {
        issuer: oauth.issuer.clone(),
        jwks_url: oauth.jwks_url.clone(),
        audience: oauth.audience.clone(),
        algorithms: oauth.algorithms.clone(),
        userinfo_url: oauth.userinfo_url.clone(),
        enrich: oauth.userinfo_claims,
    };
    TokenValidator::new(trusted.clone(), config).map(Some)
}

async fn pods(settings: &Settings) -> Result<Option<Arc<PodVerifier>>> {
    let grants = &settings.agent_grants;
    if !grants.identity_required && !grants.identity_pod_tokens {
        return Ok(None);
    }
    let Some(api) = KubernetesApi::in_cluster(variable).await? else { return Ok(None) };
    let verifier = PodVerifier::new(Arc::new(api), &grants.identity_audience, &grants.image_digest_allowlist);
    Ok(Some(Arc::new(verifier)))
}

async fn login_script(settings: &Settings) -> Result<Option<String>> {
    let config = &settings.login_script;
    if config.inline.is_some() {
        return Ok(config.inline.clone());
    }
    let Some(path) = &config.path else { return Ok(None) };
    let script = tokio::fs::read_to_string(path).await;
    script.map(Some).map_err(|e| Error::Invalid(format!("cannot read AUTH_LOGIN_SCRIPT_PATH {path}: {e}")))
}
