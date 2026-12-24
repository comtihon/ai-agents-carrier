use std::collections::BTreeMap;
use std::time::Duration;

use super::documents::BrainTeam;
use super::LlmIntegration;
use crate::reader::{settings, Reader};
use crate::Secret;

settings! {
    Slack {
        signing_secret: Option<Secret> = secret("SLACK_SIGNING_SECRET"),
        bot_token: Option<Secret> = secret("SLACK_BOT_TOKEN"),
        approvals_channel: Option<String> = optional("SLACK_APPROVALS_CHANNEL"),
    }
}

settings! {
    /// The GitHub App. Settings saved in the UI override these.
    GitHub {
        app_id: Option<String> = optional("GITHUB_APP_ID"),
        app_slug: Option<String> = optional("GITHUB_APP_SLUG"),
        /// Installation the GitHub MCP server uses by default.
        installation_id: Option<String> = optional("GITHUB_APP_INSTALLATION_ID"),
        /// Signs the App's JWT in KMS; preferred over the private key.
        kms_key_version: Option<String> = optional("GITHUB_APP_KMS_KEY_VERSION"),
        private_key: Option<Secret> = secret("GITHUB_APP_PRIVATE_KEY"),
        /// Unset: every GitHub event is refused.
        webhook_secret: Option<Secret> = secret("GITHUB_APP_WEBHOOK_SECRET"),
        client_id: Option<String> = optional("GITHUB_APP_CLIENT_ID"),
        client_secret: Option<Secret> = secret("GITHUB_APP_CLIENT_SECRET"),
        /// Apps besides this one, which `github` steps name.
        extra_apps: Vec<GitHubExtraApp> = github_extra_apps("GITHUB_EXTRA_APPS"),
        api_url: String = text("GITHUB_API_URL", "https://api.github.com"),
        web_url: String = text("GITHUB_WEB_URL", "https://github.com"),
        secret_kms_key: Option<String> = optional("GITHUB_SECRET_KMS_KEY"),
        /// A repeated delivery within this window is not processed again.
        delivery_dedup: Duration = seconds("GITHUB_DELIVERY_DEDUP_SECONDS", 259_200.0, 0.0),
        /// Window in which a rule starts one run per commit. 0: no limit.
        dedup_window: Duration = seconds("GITHUB_DEDUP_WINDOW_SECONDS", 3600.0, 0.0),
        timeout: Duration = seconds("GITHUB_TIMEOUT_SECONDS", 15.0, 0.001),
        /// How often the `github.wait_checks` job runs, at most every 60 s.
        /// 0: never.
        wait_checks_interval: Duration = seconds("GITHUB_WAIT_CHECKS_SWEEP_INTERVAL_S", 900.0, 0.0),
        /// Pull requests one pass of the `github.wait_checks` job evaluates.
        wait_checks_max_evaluations: u32 = number("GITHUB_WAIT_CHECKS_SWEEP_MAX_EVALUATIONS", 50, 1..=u32::MAX),
    }
}

impl GitHub {
    /// Whether the deployment itself configures the App: an id and a way to
    /// sign its JWT.
    pub fn is_configured(&self) -> bool {
        self.app_id.is_some() && (self.kms_key_version.is_some() || self.private_key.is_some())
    }
}

/// How every variable of an extra App begins. None of the main App's does, so
/// no name can collide with them.
pub(crate) const GITHUB_EXTRA_APP: &str = "GITHUB_EXTRA_APP_";

/// A GitHub App besides the main one: `GITHUB_EXTRA_APP_<NAME>_ID` and
/// `_PRIVATE_KEY` or `_KMS_KEY_VERSION`, dashes of the name as underscores.
#[derive(Debug, Clone)]
pub struct GitHubExtraApp {
    pub name: String,
    pub app_id: Option<String>,
    pub kms_key_version: Option<String>,
    pub private_key: Option<Secret>,
}

impl Reader<'_> {
    /// What is wrong with one App is a warning: the steps that name it say so,
    /// everything else works without it.
    fn github_extra_apps(&mut self, variable: &str) -> Vec<GitHubExtraApp> {
        let mut apps: Vec<GitHubExtraApp> = Vec::new();
        for name in self.list(variable, &[]) {
            let allowed = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-';
            let valid = name.len() <= 32
                && name.starts_with(|c: char| c.is_ascii_lowercase())
                && !name.ends_with('-')
                && name != "main";
            if !valid || !name.chars().all(allowed) || apps.iter().any(|app| app.name == name) {
                self.warnings.push(format!(
                    "{variable}: ignoring '{name}' (names are unique, not 'main', and have at most 32 lower case letters, digits and inner dashes)"
                ));
                continue;
            }
            let prefix = format!("{GITHUB_EXTRA_APP}{}", name.to_uppercase().replace('-', "_"));
            let app = GitHubExtraApp {
                app_id: self.optional(&format!("{prefix}_ID")),
                kms_key_version: self.optional(&format!("{prefix}_KMS_KEY_VERSION")),
                private_key: self.secret(&format!("{prefix}_PRIVATE_KEY")),
                name,
            };
            if app.app_id.is_none() || app.kms_key_version.is_none() && app.private_key.is_none() {
                self.warnings.push(format!(
                    "{variable}: the App '{}' cannot be used without {prefix}_ID and {prefix}_PRIVATE_KEY or \
                     {prefix}_KMS_KEY_VERSION",
                    app.name
                ));
            }
            apps.push(app);
        }
        apps
    }
}

settings! {
    /// Reading and resolving Sentry issues. With an auth token here the UI
    /// shows the settings read-only.
    Sentry {
        url: String = text("SENTRY_URL", "https://sentry.io"),
        org: Option<String> = optional("SENTRY_ORG"),
        auth_token: Option<Secret> = secret("SENTRY_AUTH_TOKEN"),
        /// Signs the webhooks Sentry sends.
        client_secret: Option<Secret> = secret("SENTRY_CLIENT_SECRET"),
        secret_kms_key: Option<String> = optional("SENTRY_SECRET_KMS_KEY"),
        /// One run per issue and workflow within this window. 0: no limit.
        dedup_window: Duration = seconds("SENTRY_DEDUP_WINDOW_SECONDS", 86_400.0, 0.0),
        timeout: Duration = seconds("SENTRY_TIMEOUT_SECONDS", 15.0, 0.001),
    }
}

settings! {
    /// The shared company memory (gbrain).
    Brain {
        /// Unset: off, unless a super admin configures it in the UI.
        url: Option<String> = optional("GBRAIN_URL"),
        api_key: Option<Secret> = secret("GBRAIN_API_KEY"),
        /// Prepended to every upstream tool name.
        tool_prefix: String = text("GBRAIN_TOOL_PREFIX", ""),
        /// Slug namespace agents write under.
        write_namespace: String = text("GBRAIN_WRITE_NAMESPACE", "carrier"),
        timeout: Duration = seconds("GBRAIN_TIMEOUT_SECONDS", 15.0, 0.001),
        maintenance_timeout: Duration = seconds("GBRAIN_MAINTENANCE_TIMEOUT_SECONDS", 90.0, 0.001),
        /// Brains of single teams, by team id or exact name.
        teams: BTreeMap<String, BrainTeam> =
            json_entries("GBRAIN_TEAMS", "a JSON object of {team id or name: {url, api_key, ...}}"),
        /// Extra slug prefixes a workflow may allow its agents to write under,
        /// in `a/b/` form.
        write_prefixes_allowed: Vec<String> = write_prefixes("GBRAIN_WRITE_PREFIXES_ALLOWED"),
        /// Falls back to the data source grant key.
        grant_signing_key: Option<Secret> = secret("BRAIN_GRANT_SIGNING_KEY"),
        grant_ttl: Duration = seconds("BRAIN_GRANT_TTL_SECONDS", 86_400.0, 1.0),
        /// OAuth2 client credentials instead of the API key.
        token_url: Option<String> = optional("GBRAIN_TOKEN_URL"),
        client_id: Option<String> = optional("GBRAIN_CLIENT_ID"),
        client_secret: Option<Secret> = secret("GBRAIN_CLIENT_SECRET"),
        token_scope: String = text("GBRAIN_TOKEN_SCOPE", ""),
        /// `client_secret_basic` or `client_secret_post`.
        token_auth_method: String = text("GBRAIN_TOKEN_AUTH_METHOD", "client_secret_basic"),
        /// Signs gbrain's wake pushes. Unset: they are refused.
        wake_secret: Option<Secret> = secret("GBRAIN_WAKE_SECRET"),
        /// Operations a `gbrain_call` step may use. Empty: the built-in list.
        call_operations: Vec<String> = list("GBRAIN_CALL_OPERATIONS", &[]),
    }
}

/// `a/b/` form of a slug prefix, or `None` for one that is unsafe or too broad
/// (fewer than two segments, `..`, a backslash).
pub fn normalize_write_prefix(prefix: &str) -> Option<String> {
    let raw = prefix.trim().trim_start_matches('/').trim_end_matches('/');
    let parts: Vec<_> = raw.split('/').collect();
    let safe = parts.iter().all(|p| !matches!(*p, "" | "." | "..")) && !raw.contains('\\');
    (safe && parts.len() >= 2).then(|| format!("{raw}/"))
}

impl Reader<'_> {
    fn write_prefixes(&mut self, name: &str) -> Vec<String> {
        let mut prefixes = Vec::new();
        for item in self.list(name, &[]) {
            match normalize_write_prefix(&item) {
                Some(prefix) if !prefixes.contains(&prefix) => prefixes.push(prefix),
                Some(_) => {}
                None => self.warnings.push(format!(
                    "{name}: dropping unsafe or too broad prefix '{item}' (needs at least two segments, no '..' or '\\')"
                )),
            }
        }
        prefixes
    }
}

settings! {
    PubSub {
        enabled: bool = flag("PUBSUB_ENABLED", false),
        /// Project of short topic and subscription names.
        project_id: Option<String> = optional("PUBSUB_PROJECT_ID"),
        /// Marks the subscriptions carrier creates itself.
        subscription_prefix: String = text("PUBSUB_SUBSCRIPTION_PREFIX", "aac-"),
        ack_deadline: Duration = seconds("PUBSUB_ACK_DEADLINE_SECONDS", 60.0, 10.0),
        max_messages: u32 = number("PUBSUB_MAX_MESSAGES", 10, 1..=u32::MAX),
        /// Acknowledge a message that does not match the step's schema instead
        /// of having it redelivered.
        drop_invalid_messages: bool = flag("PUBSUB_DROP_INVALID_MESSAGES", true),
        delete_orphaned_subscriptions: bool = flag("PUBSUB_DELETE_ORPHANED_SUBSCRIPTIONS", true),
        /// Topic globs a step may publish to. Empty: none.
        publish_allowed_topics: Vec<String> = list("PUBSUB_PUBLISH_ALLOWED_TOPICS", &[]),
    }
}

settings! {
    /// Sheets, Drive and Docs through an impersonated service account.
    GoogleWorkspace {
        /// The only account a `google` auth block may name. Unset: off.
        impersonate_service_account: Option<String> = optional("GOOGLE_IMPERSONATE_SA"),
        /// `drive.metadata.readonly` is what lets a shared document be found;
        /// keep it in a narrowed set.
        scopes: Vec<String> = list(
            "GOOGLE_IMPERSONATE_SCOPES",
            &[
                "https://www.googleapis.com/auth/spreadsheets",
                "https://www.googleapis.com/auth/drive.file",
                "https://www.googleapis.com/auth/drive.metadata.readonly",
            ]
        ),
    }
}

settings! {
    /// Language model providers. Their keys are read by name at time of use.
    Llm {
        /// Provider of a step that names none.
        default_provider: Option<String> = optional("LLM_PROVIDER"),
        integrations: Vec<LlmIntegration> = json("LLM_INTEGRATIONS", "a JSON array of integration objects"),
        /// The model that judges and summarises agent results. `None`: off.
        meta_provider: Option<String> = optional_or("META_LLM_PROVIDER", "openrouter"),
        meta_model: String = text("META_LLM_MODEL", "moonshotai/kimi-k2.6"),
        /// Forwarded to agents under their own names.
        anthropic_api_key: Option<Secret> = secret("ANTHROPIC_API_KEY"),
        openai_api_key: Option<Secret> = secret("OPENAI_API_KEY"),
        google_api_key: Option<Secret> = secret("GOOGLE_API_KEY"),
    }
}

impl Llm {
    /// Look up a provider, ignoring case.
    pub fn integration(&self, name: &str) -> Option<&LlmIntegration> {
        self.integrations.iter().find(|i| i.name.eq_ignore_ascii_case(name))
    }
}

settings! {
    OpenHands {
        base_url: String = text("OPENHANDS_BASE_URL", "http://openhands:3000"),
        api_key: Option<Secret> = secret("OPENHANDS_API_KEY"),
        timeout: Duration = seconds("OPENHANDS_TIMEOUT_SECONDS", 30.0, 0.001),
        task_timeout: Duration = seconds("OPENHANDS_TASK_TIMEOUT_SECONDS", 1800.0, 0.001),
        poll_interval: Duration = seconds("OPENHANDS_POLL_INTERVAL_SECONDS", 10.0, 0.0),
        mock: bool = flag("OPENHANDS_MOCK_MODE", true),
    }
}

settings! {
    /// Git repositories that definitions are synced from.
    DefinitionRepos {
        enabled: bool = flag("DEFINITION_REPOS_ENABLED", true),
        /// Hosts that may resolve to a private address.
        private_hosts: Vec<String> = list("DEFINITION_REPO_PRIVATE_HOSTS", &[]),
        git_timeout: Duration = seconds("DEFINITION_REPO_GIT_TIMEOUT_S", 120.0, 10.0),
        secret_kms_key: Option<String> = optional("DEFINITION_REPO_SECRET_KMS_KEY"),
        /// Author email of commits carrier writes back.
        commit_email: String = text("DEFINITION_REPO_COMMIT_EMAIL", "carrier@users.noreply.carrier"),
    }
}
