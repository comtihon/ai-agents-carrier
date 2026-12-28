use std::collections::BTreeMap;
use std::time::Duration;

use serde::Deserialize;
use serde_json::Value;

use crate::reader::{settings, Reader};
use crate::Secret;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WorkflowBackend {
    /// YAML files, everything else in memory.
    #[default]
    LocalFiles,
    MongoDb,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MongoAuth {
    /// The URI carries the credential.
    #[default]
    Uri,
    /// Carrier's Google identity; the URI must have no password.
    GcpOidc,
}

settings! {
    MongoDb {
        backend: WorkflowBackend = choice("WORKFLOW_BACKEND", "localfiles, mongodb"),
        /// Connect with [`super::Settings::mongodb_uri`], which adds the
        /// authentication options.
        uri: Secret = secret_or("MONGODB_URI", "mongodb://localhost:27017"),
        database: String = text("MONGODB_DATABASE", "langgraph_backend"),
        auth: MongoAuth = choice("MONGODB_AUTH", "uri, gcp-oidc"),
        oidc_audience: Option<String> = optional("MONGODB_OIDC_AUDIENCE"),
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StreamBackend {
    /// The local disk, lost with the pod.
    #[default]
    Local,
    Gcs,
}

settings! {
    /// The blob store: data source results, step outputs, artifacts.
    Streams {
        backend: StreamBackend = choice("STREAM_BACKEND", "local, gcs"),
        gcs_bucket: Option<String> = optional("STREAM_GCS_BUCKET"),
        gcs_prefix: String = text("STREAM_GCS_PREFIX", ""),
        /// Deadline of the startup check.
        ready_timeout: Duration = seconds("STREAM_READY_TIMEOUT_SECONDS", 10.0, 0.0),
        dir: String = text("STREAM_DIR", "/tmp/carrier-streams"),
        ttl: Duration = seconds("STREAM_TTL_SECONDS", 21_600.0, 0.0),
        /// How long what a `data` step named stays downloadable.
        artifact_ttl: Duration = seconds("DATA_ARTIFACT_TTL_SECONDS", 604_800.0, 0.0),
        /// Largest result `result_mode: ram` loads.
        read_all_max_bytes: u64 = number("STREAM_READ_ALL_MAX_BYTES", 8 * 1024 * 1024, 0..=u64::MAX),
        /// Limits of one `map_reduce` call; the first one reached applies.
        chunk_items: u64 = number("STREAM_CHUNK_ITEMS", 5000, 1..=u64::MAX),
        chunk_bytes: u64 = number("STREAM_CHUNK_BYTES", 512 * 1024, 1..=u64::MAX),
        max_chunks: u64 = number("STREAM_MAX_CHUNKS", 200, 1..=u64::MAX),
    }
}

settings! {
    /// Step outputs kept in the blob store instead of run state.
    StepOutputs {
        offload: bool = flag("STEP_OUTPUT_OFFLOAD", true),
        /// Outputs up to this size stay in state.
        inline_max_bytes: u64 = number("STEP_OUTPUT_INLINE_MAX_BYTES", 256, 0..=u64::MAX),
        /// Limit on what is loaded for one step.
        hydrate_max_bytes: u64 = number("STEP_INPUT_HYDRATE_MAX_BYTES", 32 * 1024 * 1024, 0..=u64::MAX),
        /// Limit on what one run response shows inline.
        display_max_bytes: u64 = number("STEP_OUTPUT_DISPLAY_MAX_BYTES", 2 * 1024 * 1024, 0..=u64::MAX),
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SecretStorage {
    /// In the definition.
    #[default]
    Plaintext,
    /// As a reference or KMS ciphertext.
    Protected,
}

settings! {
    /// Outbound requests of definitions and the credentials they may carry.
    DataSources {
        /// Hosts that may resolve to a private address; subdomains match.
        egress_allowed_internal_hosts: Vec<String> = list("EGRESS_ALLOWED_INTERNAL_HOSTS", &[]),
        /// Hosts each `from_config` key or `secret_ref` may be sent to. One
        /// that is not listed cannot be used.
        secret_host_bindings: BTreeMap<String, Vec<String>> = host_bindings("SECRET_HOST_BINDINGS"),
        /// Variables a template may read as `{env.NAME}`; see
        /// [`super::Settings::template_env`].
        template_env_allowlist: Vec<String> = list("TEMPLATE_ENV_ALLOWLIST", &[]),
        secret_storage: SecretStorage = choice("DATASOURCE_SECRET_STORAGE", "plaintext, protected"),
        secret_kms_key: Option<String> = optional("DATASOURCE_SECRET_KMS_KEY"),
        /// For secrets typed into the UI of any integration.
        integration_kms_key: Option<String> = optional("INTEGRATION_SECRET_KMS_KEY"),
        /// Encrypts them where no KMS key is set; see
        /// [`carrier_net::local_key`].
        integration_local_key: Option<Secret> = secret("INTEGRATION_SECRET_LOCAL_KEY"),
    }
}

impl Reader<'_> {
    /// `{"KEY": ["host", ...]}`; a single host may be a bare string.
    fn host_bindings(&mut self, name: &str) -> BTreeMap<String, Vec<String>> {
        let raw: BTreeMap<String, Value> = self.json(name, "a JSON object of {NAME: [host, ...]}");
        let mut bindings = BTreeMap::new();
        for (key, hosts) in raw {
            let hosts = match hosts {
                Value::String(host) => Some(vec![host]),
                other => serde_json::from_value::<Vec<String>>(other).ok(),
            };
            match hosts {
                Some(hosts) => drop(bindings.insert(key, hosts)),
                None => self.problems.push(format!("{name}: hosts of '{key}' must be an array of strings")),
            }
        }
        bindings
    }
}

settings! {
    /// Human approval of destructive data source operations.
    Approvals {
        /// Off: deletes run unattended.
        enabled: bool = flag("APPROVALS_ENABLED", true),
        /// Identical human decisions in a row after which the meta-LLM decides.
        auto_decide_threshold: u32 = number("APPROVAL_AUTO_DECIDE_THRESHOLD", 10, 0..=u32::MAX),
        /// How long an automatic decision can be cancelled. 0: it applies at once.
        veto_window: Duration = seconds("APPROVAL_VETO_WINDOW_SECONDS", 60.0, 0.0),
        /// How long a caller that cannot suspend waits for a person.
        wait_timeout: Duration = seconds("APPROVAL_WAIT_TIMEOUT_SECONDS", 3600.0, 0.0),
        /// How often such a caller looks for the decision.
        poll_interval: Duration = seconds("APPROVAL_POLL_INTERVAL_SECONDS", 3.0, 0.1),
    }
}

settings! {
    /// Sheet bindings whose transform a model wrote.
    SheetsCompute {
        enabled: bool = flag("SHEETS_COMPUTE_ENABLED", true),
        /// A wrong generated write damages somebody's spreadsheet.
        writes_enabled: bool = flag("SHEETS_COMPUTE_WRITES_ENABLED", false),
        /// Human approvals before the meta-LLM may answer for a write binding.
        write_probation_runs: u32 = number("SHEETS_COMPUTE_WRITE_PROBATION_RUNS", 5, 0..=u32::MAX),
        model: Option<String> = optional("SHEETS_COMPUTE_MODEL"),
        max_attempts: u32 = number("SHEETS_COMPUTE_MAX_ATTEMPTS", 3, 1..=u32::MAX),
        timeout: Duration = seconds("SHEETS_COMPUTE_TIMEOUT_SECONDS", 10.0, 0.001),
    }
}
