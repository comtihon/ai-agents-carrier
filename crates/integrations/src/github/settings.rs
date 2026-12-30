//! The GitHub integration: settings, secrets, tokens and the connection test.

use std::sync::{Arc, Mutex, PoisonError};

use carrier_core::ports::{KeyValueStore, Repository};
use carrier_core::{json, Error, Object, Result, Value};
use carrier_net::gcp::GcpClient;
use carrier_net::jws;
use serde::Serialize;

use super::api::Installation;
use super::app::AppSettings;
pub use super::app::GitHubStatus;
use super::apps::Apps;
use super::followups::Followups;
use super::installations::GitHubInstallation;
use super::policy::GitHubPolicy;
use super::tokens::{AppTokens, Permissions, Scope};
use super::NAMESPACE;
use crate::shared::claims::Claims;
use crate::shared::secrets::Vault;
use crate::shared::settings::{Clients, IntegrationDoc, Overrides, SettingsView, Source};
use crate::shared::signature;

pub(super) use super::config::{github_url, GitHubConfig, DEFAULT_API_URL, DEFAULT_WEB_URL, SECRETS};
pub use super::config::{GitHubDeployment, GitHubSettingsRequest, PlainSettings};

/// What [`GitHub`] is built from.
pub struct GitHubDeps {
    /// The `integrations` collection; `None`: settings cannot be changed.
    pub settings: Option<Arc<dyn Repository<IntegrationDoc>>>,
    /// Connected installations.
    pub installations: Arc<dyn Repository<GitHubInstallation>>,
    /// Claims and cursors.
    pub claims: Arc<dyn KeyValueStore>,
    /// Protects typed-in secrets (with `GITHUB_SECRET_KMS_KEY`, if set).
    pub vault: Vault,
    /// HTTP clients.
    pub clients: Clients,
    /// Signs for an App whose key is in Cloud KMS.
    pub gcp: Option<GcpClient>,
}

/// The settings page of the GitHub integration.
#[derive(Debug, Clone, Serialize)]
pub struct GitHubView {
    /// Plain settings, defaults filled in.
    #[serde(flatten)]
    pub plain: PlainSettings,
    /// URL to register as the App's webhook.
    pub webhook_url: String,
    /// URL to register as the App's setup URL.
    pub setup_url: String,
    /// Whether the install link can be made.
    pub can_install: bool,
    /// Whether the one-click App creation can store the key it is handed.
    pub can_create_app: bool,
}

/// The GitHub App integration.
pub struct GitHub {
    /// The App that receives events and that agents act as.
    pub(super) main: AppSettings,
    /// The others.
    pub(super) apps: Apps,
    pub(super) deps: GitHubDeps,
    policy: Overrides,
    pub(super) claims: Claims,
}

impl GitHub {
    /// An integration; nothing is contacted yet.
    pub fn new(deployment: GitHubDeployment, deps: GitHubDeps) -> Self {
        Self {
            apps: Apps::new(&deployment),
            policy: Overrides::new("github_policy", deps.settings.clone(), deps.vault.clone()),
            claims: Claims::new(Arc::clone(&deps.claims), NAMESPACE),
            main: AppSettings::new("github".into(), true, deployment, &deps),
            deps,
        }
    }

    /// The settings of the main App in effect; `None` when it is not set up.
    pub(super) async fn config(&self) -> Result<Option<Arc<GitHubConfig>>> {
        self.main.config().await
    }

    pub(super) async fn require(&self) -> Result<Arc<GitHubConfig>> {
        match self.config().await? {
            Some(config) => Ok(config),
            None => Err(self.main.overrides.missing("GitHub").await),
        }
    }

    /// Whether an administrator turned it off.
    pub async fn is_off(&self) -> Result<bool> {
        self.main.overrides.is_off().await
    }

    /// Turn it on or off, with every App; the settings stay.
    pub async fn turn(&self, on: bool, actor: Option<&str>) -> Result<()> {
        self.main.overrides.turn(on, actor).await?;
        self.main.invalidate().await;
        for name in self.app_names().await? {
            self.app(&name).invalidate().await;
        }
        Ok(())
    }

    /// Where the settings of the main App come from, also while it is off.
    pub async fn source(&self) -> Result<Option<Source>> {
        let deployed = self.main.deployment.configured().then_some(Source::Env);
        Ok(self.main.overrides.load().await?.map(|_| Source::Ui).or(deployed))
    }

    fn tokens(&self, config: &GitHubConfig) -> Result<Arc<AppTokens>> {
        self.main.tokens(config)
    }

    /// Actions in a connected installation that is not suspended.
    pub async fn client(&self, installation: u64) -> Result<Installation> {
        let config = self.require().await?;
        let refuse = |why: &str| Err(Error::Conflict(format!("installation {installation} is {why}")));
        match self.installation(installation).await? {
            None => refuse("not connected to carrier"),
            Some(i) if i.details.suspended => refuse("suspended"),
            Some(_) => Ok(Installation { tokens: self.tokens(&config)?, scope: Scope::everything(installation) }),
        }
    }

    /// Actions with a token that is limited as an agent's is
    /// ([`Self::installation_token`]).
    pub(super) async fn narrowed(&self, repositories: &[String], permissions: &Permissions) -> Result<Installation> {
        let config = self.require().await?;
        let installation = self.select_installation(&config, repositories).await?;
        let scope = Scope::of_agent(installation, repositories, permissions);
        Ok(Installation { tokens: self.tokens(&config)?, scope })
    }

    /// Actions in the installation an event names, else in the one that serves
    /// `repository`.
    pub async fn client_for(&self, installation: &str, repository: &str) -> Result<Installation> {
        let installation = installation.trim();
        let id = if installation.is_empty() {
            self.select_installation(&*self.require().await?, &[repository.to_owned()]).await?
        } else {
            let invalid = |_| Error::Invalid(format!("not a GitHub installation id: '{installation}'"));
            installation.parse().map_err(invalid)?
        };
        self.client(id).await
    }

    /// Whether a token could be minted: an App with a key and an installation.
    pub async fn can_mint_tokens(&self) -> bool {
        let Ok(Some(config)) = self.config().await else { return false };
        let has_key = !(config.kms_key_version.is_empty() && config.private_key.is_empty());
        has_key
            && match self.select_installation(&config, &[]).await {
                Ok(_) => true,
                Err(_) => self.installations().await.is_ok_and(|all| all.iter().any(|i| !i.details.suspended)),
            }
    }

    /// A token for an agent or a tool server, narrowed to `repositories`
    /// (`owner/name`) and `permissions` when given. Workflow files are only
    /// within reach when `permissions` names them.
    pub async fn installation_token(&self, repositories: &[String], permissions: &Permissions) -> Result<String> {
        self.narrowed(repositories, permissions).await?.token().await
    }

    /// Forget a token GitHub refused; the next one is minted anew.
    pub async fn invalidate_token(&self, repositories: &[String], permissions: &Permissions) -> Result<()> {
        self.narrowed(repositories, permissions).await?.forget_token().await;
        Ok(())
    }

    /// What the installation serving `repositories` was granted, if known.
    pub async fn granted_permissions(&self, repositories: &[String]) -> Option<Permissions> {
        let config = self.require().await.ok()?;
        let installation = self.select_installation(&config, repositories).await.ok()?;
        self.tokens(&config).ok()?.permissions(installation).await
    }

    /// Check `X-Hub-Signature-256` over the raw body. `false` without a
    /// webhook secret.
    pub async fn verify_signature(&self, body: &[u8], header: Option<&str>) -> bool {
        let config = self.config().await.unwrap_or_else(|error| {
            tracing::error!(%error, "the GitHub settings cannot be read, so no delivery can be verified");
            None
        });
        let Some(config) = config else { return false };
        let header = header.unwrap_or_default().trim();
        // GitHub always names the algorithm; a bare digest is not from GitHub.
        header.to_lowercase().starts_with("sha256=") && signature::valid(&config.webhook_secret, body, header)
    }

    /// Whether carrier can act as the App. Kept for a short while.
    pub async fn status(&self) -> GitHubStatus {
        self.main.probe().await.status
    }

    /// What GitHub calls the App, which is how its reviews are signed. The
    /// configured name may be missing or wrong, so it counts only while GitHub
    /// does not say.
    pub(super) async fn app_slug(&self) -> Result<String> {
        let configured = self.require().await?.app_slug.clone();
        let slug = self.status().await.app_slug.unwrap_or(configured);
        if slug.is_empty() {
            return Err(Error::Unavailable("GitHub does not say what carrier's App is called; try again".into()));
        }
        Ok(slug)
    }

    /// The login of what carrier's App writes.
    pub(super) async fn own_bot(&self) -> Result<String> {
        Ok(format!("{}[bot]", self.app_slug().await?))
    }

    pub(super) fn base_notes(&self) -> super::base::Notes {
        super::base::Notes::new(Arc::clone(&self.deps.claims))
    }

    pub(super) fn followups(&self) -> Followups {
        Followups::new(Arc::clone(&self.deps.claims))
    }

    /// [`Self::status`] asked anew.
    pub async fn test_connection(&self) -> GitHubStatus {
        self.main.probe_again().await.status
    }

    /// The settings page.
    pub async fn describe(&self, webhook_url: &str, setup_url: &str) -> Result<SettingsView<GitHubView>> {
        let doc = self.main.overrides.load().await?;
        let deployed = self.main.deployment.deployed();
        let GitHubStatus { status, app_slug } = self.status().await;
        let mut plain = self.main.plain(doc.as_ref());
        let or_default = |url: &mut String, default: &str| {
            if url.is_empty() {
                default.clone_into(url);
            }
        };
        or_default(&mut plain.api_url, DEFAULT_API_URL);
        or_default(&mut plain.web_url, DEFAULT_WEB_URL);
        let has_webhook_secret = match &doc {
            Some(doc) => doc.secret("webhook_secret").kind().is_some(),
            None => deployed.as_ref().is_some_and(|d| d.contains(&"webhook_secret")),
        };
        let can_install = !plain.app_slug.is_empty() && has_webhook_secret;
        // What GitHub says wins over what was typed in.
        plain.app_slug = app_slug.unwrap_or(plain.app_slug);
        let fields = GitHubView {
            can_install,
            can_create_app: self.main.can_store_keys(),
            webhook_url: webhook_url.to_owned(),
            setup_url: setup_url.to_owned(),
            plain,
        };
        Ok(self.main.overrides.view(doc.as_ref(), deployed.as_deref(), &SECRETS, fields, status))
    }

    /// Store or change the override of the App.
    pub async fn save(&self, update: &GitHubSettingsRequest, actor: Option<&str>) -> Result<()> {
        self.main.save(update, actor).await
    }

    /// Remove the override: the deployment's App, if any, is used again.
    pub async fn delete(&self) -> Result<()> {
        self.main.delete().await
    }

    /// The routing policy. A stored one that is invalid routes nothing.
    pub async fn policy(&self) -> Result<GitHubPolicy> {
        let mut policy = in_effect(self.policy.load().await?.as_ref());
        if !policy.rules.is_empty() {
            // Not known: then no pull request is taken for carrier's own.
            let bot = self.own_bot().await.unwrap_or_default();
            policy.rules.iter_mut().for_each(|rule| rule.own_bot.clone_from(&bot));
        }
        Ok(policy)
    }

    /// The stored policy for adding to it.
    pub(super) async fn policy_to_change(&self) -> Result<GitHubPolicy> {
        to_change(self.policy.load().await?.as_ref())
    }

    /// Change the stored policy, whoever else changes it at the same time.
    /// `change` may be asked more than once; what it returns comes from the
    /// call whose policy was stored.
    pub(super) async fn change_policy<T: Send>(
        &self,
        actor: Option<&str>,
        change: impl Fn(GitHubPolicy) -> Result<(GitHubPolicy, T)> + Send + Sync,
    ) -> Result<T> {
        let result = Mutex::new(None);
        let apply = |doc: Option<&IntegrationDoc>| {
            let before = to_change(doc)?;
            let (after, answer) = change(before.clone())?;
            *result.lock().unwrap_or_else(PoisonError::into_inner) = Some(answer);
            if after == before {
                Ok(None)
            } else {
                fields_of(&after).map(Some)
            }
        };
        self.policy.change(actor, apply).await?;
        let answer = result.into_inner().unwrap_or_else(PoisonError::into_inner);
        answer.ok_or_else(|| Error::internal("the policy was not changed"))
    }

    /// The policy page.
    pub async fn describe_policy(&self) -> Result<PolicyView> {
        let doc = self.policy.load().await?;
        Ok(PolicyView {
            policy: in_effect(doc.as_ref()),
            known_events: super::events::EventKind::ALL.iter().map(|k| k.as_str()).collect(),
            editable: self.policy.editable(),
            revision: revision_of(doc.as_ref()),
            updated_by: doc.as_ref().and_then(|d| d.updated_by.clone()),
            updated_at: doc.and_then(|d| d.updated_at).map(|t| t.to_rfc3339()),
        })
    }

    /// Validate and store a policy. Unknown top-level keys are ignored. With
    /// the `revision` it was made from, a policy that somebody changed since is
    /// not replaced.
    pub async fn save_policy(&self, body: &Object, actor: Option<&str>) -> Result<()> {
        self.policy.require_store()?;
        let from = match body.get("revision") {
            None | Some(Value::Null) => None,
            Some(Value::String(revision)) => Some(revision),
            Some(_) => return Err(Error::Invalid("revision is not a text".into())),
        };
        let says_queue = body.contains_key("merge_queue");
        let known = [
            "rules",
            "auto_merge",
            "merge_queue",
            "dependabot_groups",
            "research_in_public_repos",
            "research_repositories",
        ];
        let body: Object =
            body.iter().filter(|(k, _)| known.contains(&k.as_str())).map(|(k, v)| (k.clone(), v.clone())).collect();
        let fields = fields_of(&GitHubPolicy::parse(body.into())?)?;
        let replace = |stored: Option<&IntegrationDoc>| {
            if from.is_some_and(|from| *from != revision_of(stored)) {
                let why = "somebody changed the GitHub policy in the meantime: load it again and repeat your change";
                return Err(Error::Conflict(why.into()));
            }
            let mut fields = fields.clone();
            // A page that does not know the queue must not switch it off.
            if let (false, Some(queue)) = (says_queue, stored.and_then(|doc| doc.fields.get("merge_queue"))) {
                fields.insert("merge_queue".into(), queue.clone());
            }
            Ok(Some(fields))
        };
        self.policy.change(actor, replace).await
    }
}

fn in_effect(doc: Option<&IntegrationDoc>) -> GitHubPolicy {
    let Some(doc) = doc else { return GitHubPolicy::default() };
    let parsed = GitHubPolicy::parse(doc.fields.clone().into()).or_else(|error| {
        // A newer carrier may know more modes. This one leaves the queue alone; the rules still hold.
        let mut others = doc.fields.clone();
        if others.remove("merge_queue").is_none() {
            return Err(error);
        }
        let policy = GitHubPolicy::parse(others.into())?;
        tracing::warn!(%error, "the stored merge queue is invalid and off; the rest of the GitHub policy applies");
        Ok(policy)
    });
    parsed.unwrap_or_else(|error: Error| {
        tracing::error!(%error, "the stored GitHub policy is invalid; no rule applies until it is saved again");
        GitHubPolicy::default()
    })
}

/// One that is invalid is not replaced unasked, because the rules in it would
/// be lost.
fn to_change(doc: Option<&IntegrationDoc>) -> Result<GitHubPolicy> {
    let Some(doc) = doc else { return Ok(GitHubPolicy::default()) };
    GitHubPolicy::parse(doc.fields.clone().into())
        .map_err(|error| Error::Conflict(format!("the stored GitHub policy is invalid, repair it first: {error}")))
}

fn fields_of(policy: &GitHubPolicy) -> Result<Object> {
    match json!(policy) {
        Value::Object(fields) => Ok(fields),
        _ => Err(Error::internal("policy is not an object")),
    }
}

/// Names what is stored, whoever wrote it: a counter would not notice a writer
/// that does not count.
fn revision_of(doc: Option<&IntegrationDoc>) -> String {
    let Some(doc) = doc else { return "none".into() };
    let digest = jws::hmac_sha256(b"carrier-github-policy", json!([doc.fields, doc.updated_at]).to_string().as_bytes());
    digest.iter().take(8).map(|byte| format!("{byte:02x}")).collect()
}

/// The policy page.
#[derive(Debug, Clone, Serialize)]
pub struct PolicyView {
    /// The policy in effect.
    #[serde(flatten)]
    pub policy: GitHubPolicy,
    /// What a rule's `events` may name.
    pub known_events: Vec<&'static str>,
    /// Whether it can be saved.
    pub editable: bool,
    /// Send it back when storing a change, so that it does not undo anybody
    /// else's.
    pub revision: String,
    /// Who saved it.
    pub updated_by: Option<String>,
    /// When, RFC 3339.
    pub updated_at: Option<String>,
}

/// SHA-256 based key that signs install states, derived from the webhook secret.
pub(super) fn state_key(config: &GitHubConfig) -> Vec<u8> {
    jws::hmac_sha256(config.webhook_secret.as_bytes(), b"carrier-github-install-state")
}

#[cfg(test)]
#[path = "settings_tests.rs"]
mod tests;
