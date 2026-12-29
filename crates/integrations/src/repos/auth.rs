//! What an administrator enters for a repository, and its secrets.

use std::sync::Arc;

use carrier_core::model::Visibility;
use carrier_core::ports::SecretSource;
use carrier_core::{Error, Result, Value};
use carrier_net::mask::masker;
use serde::Deserialize;
use uuid::Uuid;

use super::git::Credentials;
use super::model::{AuthKind, DefinitionRepo, RepoAuth, RepoMode, RepoSecret, SourceOfTruth};
use super::target::{check_ref, is_commit, Scheme, Target};
use crate::github::GitHub;
use crate::shared::secrets::{SecretCodec, SecretInput, Vault};
use crate::shared::signature;

/// Shortest and longest `poll_interval_s`.
const POLL_INTERVALS: std::ops::RangeInclusive<u64> = 60..=86_400;

/// A secret as it is entered: exactly one of the three.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct RepoSecretInput {
    /// A value or a reference to the secret store.
    #[serde(flatten)]
    pub secret: SecretInput,
    /// Name of a backend config value.
    pub from_config: Option<String>,
}

/// Credentials as they are entered. A secret that is left out stays as stored.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct AuthInput {
    /// Which of the fields count.
    pub kind: AuthKind,
    /// For a token.
    pub username: Option<String>,
    /// The token.
    pub token: Option<RepoSecretInput>,
    /// The deploy key.
    pub private_key: Option<RepoSecretInput>,
    /// The server's host key lines.
    pub known_hosts: Option<String>,
}

/// Body of `POST /definition-repos` and `PUT /definition-repos/{id}`.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct RepoInput {
    /// Needed to create one; an update takes it from the path.
    pub id: Option<String>,
    /// Display name.
    pub name: String,
    /// `https://`, `ssh://` or `git@host:path`.
    pub url: String,
    /// Branch, tag or commit.
    #[serde(rename = "ref")]
    pub git_ref: String,
    /// Folder with the definitions.
    pub path: String,
    /// Who is right; decides the mode together with `mode`.
    pub source_of_truth: Option<SourceOfTruth>,
    /// `read_only` when neither this nor `source_of_truth` is given.
    pub mode: Option<RepoMode>,
    /// Of every item.
    pub visibility: Visibility,
    /// With visibility `team`.
    pub team_id: Option<String>,
    /// With visibility `private`; the caller when left out.
    pub owner_id: Option<String>,
    /// May bring what executes code or widens access.
    pub trusted: bool,
    /// Delete items whose file is gone.
    pub prune: bool,
    /// Synced at all.
    pub enabled: bool,
    /// Longest time between two fetches.
    pub poll_interval_s: u64,
    /// Credentials.
    pub auth: AuthInput,
}

impl Default for RepoInput {
    fn default() -> Self {
        Self {
            id: None,
            name: String::new(),
            url: String::new(),
            git_ref: DefinitionRepo::default_ref(),
            path: String::new(),
            source_of_truth: None,
            mode: None,
            visibility: Visibility::Public,
            team_id: None,
            owner_id: None,
            trusted: false,
            prune: true,
            enabled: true,
            poll_interval_s: DefinitionRepo::default_interval(),
            auth: AuthInput::default(),
        }
    }
}

fn invalid<T>(message: impl Into<String>) -> Result<T> {
    Err(Error::Invalid(message.into()))
}

fn filled(text: Option<&String>) -> Option<&str> {
    text.map(|t| t.trim()).filter(|t| !t.is_empty())
}

/// Whether `id` can name a repository.
pub(super) fn check_id(id: &str) -> Result<()> {
    let word = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit();
    let inner = id.chars().all(|c| word(c) || c == '-');
    if inner && id.len() <= 40 && id.starts_with(word) && id.ends_with(word) {
        return Ok(());
    }
    invalid("id: lowercase letters, digits and dashes, at most 40 characters")
}

impl RepoInput {
    /// From a request body.
    pub fn parse(body: Value) -> Result<Self> {
        if !body.is_object() {
            return invalid("the body must be a JSON object");
        }
        serde_json::from_value(body).or_else(|error| invalid(error.to_string()))
    }

    /// The mode asked for.
    pub(super) fn chosen_mode(&self) -> RepoMode {
        match self.source_of_truth {
            Some(truth) => truth.mode(self.mode),
            None => self.mode.unwrap_or_default(),
        }
    }

    /// Tidy up and check everything that needs no lookup.
    pub(super) fn checked(mut self) -> Result<(Self, Target)> {
        for text in [&mut self.url, &mut self.git_ref] {
            *text = text.trim().to_owned();
        }
        self.path = self.path.trim().trim_matches('/').to_owned();
        for (field, text, longest) in [
            ("name", self.name.as_str(), 120),
            ("url", &self.url, 500),
            ("auth.username", self.auth.username.as_deref().unwrap_or_default(), 200),
            ("auth.known_hosts", self.auth.known_hosts.as_deref().unwrap_or_default(), 20_000),
        ] {
            if text.chars().count() > longest {
                return invalid(format!("{field}: at most {longest} characters"));
            }
        }
        let allowed = |c: char| c.is_ascii_alphanumeric() || "._/-".contains(c);
        let parts_ok = self.path.is_empty() || !self.path.split('/').any(|part| matches!(part, "" | "." | ".."));
        if self.path.len() > 200 || !self.path.chars().all(allowed) || !parts_ok {
            return invalid("path: a relative folder inside the repository, without '..'");
        }
        if !POLL_INTERVALS.contains(&self.poll_interval_s) {
            let (shortest, longest) = (POLL_INTERVALS.start(), POLL_INTERVALS.end());
            return invalid(format!("poll_interval_s: between {shortest} and {longest} seconds"));
        }
        let target = Target::parse(&self.url)?;
        if !is_commit(&self.git_ref) {
            check_ref(&self.git_ref)?;
        } else if self.chosen_mode() == RepoMode::ReadWrite {
            return invalid("a read-write repository must follow a branch, not a commit");
        } else if self.chosen_mode().exports() {
            return invalid("a repository that takes changes from carrier must follow a branch, not a commit");
        }
        if self.chosen_mode().exports() && self.visibility == Visibility::Private {
            return invalid(
                "a repository that takes changes from carrier is 'public' or 'team': private items stay out of git",
            );
        }
        if self.visibility == Visibility::Team && filled(self.team_id.as_ref()).is_none() {
            return invalid("visibility 'team' needs team_id");
        }
        let ssh = target.scheme == Scheme::Ssh;
        match self.auth.kind {
            AuthKind::Token if target.scheme != Scheme::Https => invalid("token authentication needs an https:// URL"),
            AuthKind::GithubApp if target.scheme != Scheme::Https => invalid("the GitHub App needs an https:// URL"),
            AuthKind::Ssh if !ssh => invalid("SSH authentication needs an ssh:// or git@host:path URL"),
            AuthKind::Ssh if filled(self.auth.known_hosts.as_ref()).is_none() => {
                invalid("SSH needs known_hosts: the server's host key line(s), e.g. from `ssh-keyscan <host>`")
            }
            AuthKind::None | AuthKind::Token if ssh => {
                invalid("an SSH URL needs SSH authentication (a deploy key and known_hosts)")
            }
            _ => Ok(()),
        }?;
        Ok((self, target))
    }
}

/// The headers that authenticate a push notification.
#[derive(Debug, Clone, Default)]
pub struct WebhookProof {
    /// `x-hub-signature-256`.
    pub signature_256: Option<String>,
    /// `x-hub-signature`; only SHA-256 counts.
    pub signature: Option<String>,
    /// `x-gitlab-token`: the secret itself.
    pub gitlab_token: Option<String>,
}

impl WebhookProof {
    pub(super) fn proves(&self, secret: &str, body: &[u8]) -> bool {
        let mut signatures = [&self.signature_256, &self.signature].into_iter().flatten();
        signatures.any(|given| signature::valid(secret, body, given))
            || self.gitlab_token.as_ref().is_some_and(|t| !t.is_empty() && signature::same_secret(t, secret))
    }
}

/// Protects and reveals the secrets of repositories.
pub(super) struct Secrets {
    pub codec: SecretCodec,
    /// Backend config values that may leave carrier.
    pub config: Arc<dyn SecretSource>,
    /// `WEBHOOK_SECRET`.
    pub webhook_key: Option<String>,
    /// Makes the tokens of [`AuthKind::GithubApp`].
    pub github: Option<Arc<GitHub>>,
}

fn label(field: &str) -> String {
    field.replace('_', " ")
}

impl Secrets {
    pub fn new(
        vault: Vault,
        config: Arc<dyn SecretSource>,
        webhook_key: Option<String>,
        github: Option<Arc<GitHub>>,
    ) -> Self {
        let webhook_key = webhook_key.filter(|key| !key.is_empty());
        Self { codec: SecretCodec::new("definition-repo", vault), config, webhook_key, github }
    }

    fn github(&self) -> Result<&GitHub> {
        self.github.as_deref().ok_or_else(|| Error::Conflict("this carrier has no GitHub integration".into()))
    }

    async fn config_value(&self, name: &str) -> Result<Option<String>> {
        Ok(self.config.get(name).await?.map(|v| v.trim().to_owned()).filter(|v| !v.is_empty()))
    }

    async fn protect(&self, repo: &str, field: &str, given: &RepoSecretInput, target: &Target) -> Result<RepoSecret> {
        let from_config = filled(given.from_config.as_ref());
        let (value, reference) = (filled(given.secret.value.as_ref()), filled(given.secret.secret_ref.as_ref()));
        if [from_config, value, reference].iter().flatten().count() != 1 {
            return invalid(format!("{}: give exactly one of value, secret_ref or from_config", label(field)));
        }
        let url = target.binding_url();
        if let Some(name) = from_config {
            self.codec.check_binding(name, &url)?;
            if self.config_value(name).await?.is_none() {
                return invalid(format!(
                    "{field}: backend config key '{name}' is not set (it must end in _TOKEN, _SECRET, _API_KEY …)"
                ));
            }
            return Ok(RepoSecret { from_config: name.to_owned(), ..RepoSecret::default() });
        }
        let stored = self.codec.protect(&format!("{repo}:{field}"), &given.secret, &url).await?;
        Ok(RepoSecret { stored: stored.unwrap_or_default(), ..RepoSecret::default() })
    }

    async fn reveal(&self, repo: &DefinitionRepo, field: &str, secret: Option<&RepoSecret>) -> Result<String> {
        let Some(secret) = secret else { return Ok(String::new()) };
        if !secret.from_config.is_empty() {
            let missing = || {
                let name = &secret.from_config;
                Error::Unavailable(format!("{field}: backend config key '{name}' is not set"))
            };
            let value = self.config_value(&secret.from_config).await?.ok_or_else(missing)?;
            masker().add(&value);
            return Ok(value);
        }
        let url = Target::parse(&repo.url)?.binding_url();
        self.codec.reveal(&format!("{}:{field}", repo.id), &secret.stored, &url).await
    }

    /// The credentials to store: those given, or `current` ones that still fit.
    pub async fn auth(
        &self,
        id: &str,
        given: &AuthInput,
        target: &Target,
        current: Option<(&RepoAuth, &Target)>,
    ) -> Result<RepoAuth> {
        let mut auth = RepoAuth { kind: given.kind, ..RepoAuth::default() };
        let current = current.filter(|(auth, _)| auth.kind == given.kind);
        match given.kind {
            AuthKind::None => {}
            AuthKind::Token => {
                auth.username = filled(given.username.as_ref()).map(str::to_owned);
                let stored = current.map(|(auth, old)| (auth.token.as_ref(), old));
                auth.token = Some(self.secret(id, "token", given.token.as_ref(), target, stored).await?);
            }
            AuthKind::Ssh => {
                auth.known_hosts = filled(given.known_hosts.as_ref()).map(str::to_owned);
                let stored = current.map(|(auth, old)| (auth.private_key.as_ref(), old));
                let key = self.secret(id, "private_key", given.private_key.as_ref(), target, stored).await?;
                auth.private_key = Some(key);
            }
            // Settings can be changed while the App is off.
            AuthKind::GithubApp if current.is_some_and(|(_, old)| old.url == target.url) => {}
            AuthKind::GithubApp => drop(self.github()?.repository_at(&target.url).await?),
        }
        Ok(auth)
    }

    async fn secret(
        &self,
        id: &str,
        field: &str,
        given: Option<&RepoSecretInput>,
        target: &Target,
        current: Option<(Option<&RepoSecret>, &Target)>,
    ) -> Result<RepoSecret> {
        if let Some(given) = given {
            return self.protect(id, field, given, target).await;
        }
        let Some((Some(stored), old)) = current else {
            return invalid(format!("{} is required for this kind of authentication", label(field)));
        };
        if old.host != target.host {
            if !stored.stored.secret_enc.is_empty() {
                let label = label(field);
                return invalid(format!("the host changed: enter the {label} again (it is bound to the old host)"));
            }
            for name in [&stored.stored.secret_ref, &stored.from_config].into_iter().filter(|name| !name.is_empty()) {
                self.codec.check_binding(name, &target.binding_url())?;
            }
        }
        Ok(stored.clone())
    }

    /// The credentials in plain text.
    pub async fn credentials(&self, repo: &DefinitionRepo) -> Result<Credentials> {
        let auth = &repo.auth;
        Ok(match auth.kind {
            AuthKind::None => Credentials::None,
            AuthKind::Token => Credentials::Token {
                username: auth.username.clone(),
                token: self.reveal(repo, "token", auth.token.as_ref()).await?,
            },
            AuthKind::Ssh => Credentials::Ssh {
                private_key: self.reveal(repo, "private_key", auth.private_key.as_ref()).await?,
                known_hosts: auth.known_hosts.clone().unwrap_or_default(),
            },
            AuthKind::GithubApp => {
                let write = repo.mode != RepoMode::ReadOnly;
                let token = self.github()?.git_token(&repo.url, write).await?;
                masker().add(&token);
                Credentials::Token { username: None, token }
            }
        })
    }

    fn derive(&self, repo: &str, nonce: &str) -> Option<String> {
        let key = self.webhook_key.as_deref()?;
        Some(signature::sign(key, format!("definition-repo:{repo}:{nonce}").as_bytes()))
    }

    /// A new webhook secret in its stored form and in plain text: encrypted
    /// when there is a key, else derived from the deployment's. `None` when
    /// there is neither, and so no webhook.
    pub async fn new_webhook_secret(&self, repo: &str, target: &Target) -> Result<Option<(RepoSecret, String)>> {
        let random = || Uuid::new_v4().simple().to_string();
        if self.codec.can_encrypt() {
            let value = random() + &random();
            let given = RepoSecretInput { secret: SecretInput::typed(&value), from_config: None };
            return Ok(Some((self.protect(repo, "webhook_secret", &given, target).await?, value)));
        }
        let nonce = random();
        Ok(self.derive(repo, &nonce).map(|value| (RepoSecret { derived: nonce, ..RepoSecret::default() }, value)))
    }

    /// The webhook secret of `repo` in plain text.
    pub async fn webhook_secret(&self, repo: &DefinitionRepo) -> Result<Option<String>> {
        let Some(secret) = &repo.webhook_secret else { return Ok(None) };
        if !secret.derived.is_empty() {
            return Ok(self.derive(&repo.id, &secret.derived));
        }
        let value = self.reveal(repo, "webhook_secret", Some(secret)).await?;
        Ok(Some(value).filter(|value| !value.is_empty()))
    }
}
