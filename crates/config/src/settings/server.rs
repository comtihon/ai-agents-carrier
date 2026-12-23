use std::time::Duration;

use crate::reader::settings;
use crate::secret::Secret;

settings! {
    /// The process itself and its public addresses.
    App {
        name: String = text("APP_NAME", "AI Agents Carrier"),
        environment: String = text("ENVIRONMENT", "local"),
        api_prefix: String = text("API_PREFIX", "/api/v1"),
        debug: bool = flag("DEBUG", false),
        port: u16 = number("PORT", 8000, 1..=u16::MAX),
        /// Public URL of this service.
        base_url: String = text("BASE_URL", "http://localhost:8000"),
        /// carrier-bridge, for links shown to people.
        ui_base_url: Option<String> = optional("UI_BASE_URL"),
        /// CORS.
        allowed_origins: Vec<String> = list("ALLOWED_ORIGINS", &["http://localhost:3000"]),
        /// Workflow definitions shipped as YAML files.
        graph_definitions_path: String = text("GRAPH_DEFINITIONS_PATH", "graphs"),
        /// Default workflows of the integrations, one folder each.
        integration_packs_path: String = text("INTEGRATION_PACKS_PATH", "graphs/integrations"),
        /// Signs `webhook` triggers without a secret of their own.
        webhook_secret: Option<Secret> = secret("WEBHOOK_SECRET"),
    }
}

settings! {
    /// Carrier's own errors, sent to a Sentry project. Off without a DSN.
    ErrorReporting {
        dsn: Option<Secret> = secret("SENTRY_DSN"),
        environment: String = text("SENTRY_ENVIRONMENT", "production"),
        /// `None`: carrier's version.
        release: Option<String> = optional("SENTRY_RELEASE"),
        /// Fraction of requests traced.
        traces_sample_rate: f64 = number("SENTRY_TRACES_SAMPLE_RATE", 0.0, 0.0..=1.0),
    }
}

settings! {
    /// Which replica executes a run, and when a peer takes it over.
    RunOwnership {
        /// Off: no leases or fencing; for a single replica only.
        enabled: bool = flag("RUN_OWNERSHIP_ENABLED", true),
        lease_ttl: Duration = seconds("RUN_LEASE_TTL_S", 60.0, 0.001),
        heartbeat: Duration = seconds("RUN_HEARTBEAT_S", 15.0, 0.001),
        /// Longest a resume waits for another replica to let go of a run.
        acquire_wait: Duration = seconds("RUN_ACQUIRE_WAIT_S", 15.0, 0.0),
        takeover_interval: Duration = seconds("RUN_TAKEOVER_INTERVAL_S", 15.0, 0.001),
        /// A running run without a lease is taken over after this long without
        /// a write.
        unowned_grace: Duration = seconds("RUN_UNOWNED_GRACE_S", 60.0, 0.0),
        /// Resumes in a row without a completed step before a run is failed
        /// and its workflow disabled. 0: never.
        recovery_max_attempts: u32 = number("RUN_RECOVERY_MAX_ATTEMPTS", 3, 0..=u32::MAX),
    }
}

settings! {
    /// The scheduler of `cron` triggers.
    Schedules {
        poll: Duration = seconds("SCHEDULE_POLL_S", 5.0, 0.001),
        claim_ttl: Duration = seconds("SCHEDULE_CLAIM_TTL_S", 120.0, 0.001),
        /// A fire found later than this is a misfire.
        misfire_grace: Duration = seconds("CRON_MISFIRE_GRACE_S", 300.0, 0.0),
    }
}

settings! {
    /// Handing over from an old process to a new one, so that one instance at
    /// a time serves runners and runs.
    InstanceTakeover {
        /// `None`: on for Cloud Run with MongoDB. See
        /// [`super::Settings::instance_takeover_active`].
        enabled: Option<bool> = optional_flag("INSTANCE_TAKEOVER_ENABLED"),
        poll: Duration = seconds("INSTANCE_TAKEOVER_POLL_S", 5.0, 0.0),
        /// An instance silent for twice this plus a poll counts as dead.
        heartbeat: Duration = seconds("INSTANCE_TAKEOVER_HEARTBEAT_S", 15.0, 0.0),
        claim_delay: Duration = seconds("INSTANCE_TAKEOVER_CLAIM_DELAY_S", 10.0, 0.0),
        handover_timeout: Duration = seconds("INSTANCE_TAKEOVER_HANDOVER_TIMEOUT_S", 60.0, 0.0),
        /// Claim only once a real request reached this process.
        traffic_gate: bool = flag("INSTANCE_TAKEOVER_TRAFFIC_GATE", true),
        /// Requests to these path prefixes do not count as real.
        probe_paths: Vec<String> = list("INSTANCE_TAKEOVER_PROBE_PATHS", &["/health", "/ready"]),
        /// More claims than this within the window stop the takeover: the
        /// instances keep displacing each other. 0: no limit.
        churn_max_claims: u32 = number("INSTANCE_TAKEOVER_CHURN_MAX_CLAIMS", 4, 0..=u32::MAX),
        churn_window: Duration = seconds("INSTANCE_TAKEOVER_CHURN_WINDOW_S", 900.0, 0.0),
        key: Option<String> = optional("INSTANCE_TAKEOVER_KEY"),
        /// Set by Cloud Run.
        cloud_run_service: Option<String> = optional("K_SERVICE"),
        cloud_run_revision: Option<String> = optional("K_REVISION"),
    }
}

impl InstanceTakeover {
    /// What separates carrier services that share a database.
    pub fn document_key(&self) -> &str {
        self.key.as_deref().or(self.cloud_run_service.as_deref()).unwrap_or("carrier")
    }
}
