use std::collections::BTreeMap;

use carrier_core::model::{Document, ItemSource, Ownership, Visibility};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::shared::secrets::StoredSecret;

/// Whether carrier writes edits back.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RepoMode {
    /// Items are changed in git only.
    #[default]
    ReadOnly,
    /// Edits of agents and workflows are pushed before carrier stores them.
    ReadWrite,
    /// Carrier is the source of truth; git holds a copy.
    Backup,
    /// Changes go both ways, and carrier never waits for git.
    Both,
}

/// Who is right, as administrators choose it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceOfTruth {
    /// Items are changed in git only.
    Git,
    /// Every change in carrier is copied to git.
    Carrier,
    /// Items are changed on both sides.
    Both,
}

impl SourceOfTruth {
    /// The mode that stands for it. `mode`: the one asked for as well, which
    /// may be more precise.
    pub(super) fn mode(self, mode: Option<RepoMode>) -> RepoMode {
        match mode.filter(|mode| mode.source_of_truth() == self) {
            Some(mode) => mode,
            None => match self {
                Self::Git => RepoMode::ReadOnly,
                Self::Carrier => RepoMode::Backup,
                Self::Both => RepoMode::Both,
            },
        }
    }
}

impl RepoMode {
    fn name(self) -> &'static str {
        match self {
            Self::ReadOnly => "read_only",
            Self::ReadWrite => "read_write",
            Self::Backup => "backup",
            Self::Both => "both",
        }
    }

    /// What administrators see.
    pub fn source_of_truth(self) -> SourceOfTruth {
        match self {
            Self::ReadOnly => SourceOfTruth::Git,
            Self::Backup => SourceOfTruth::Carrier,
            Self::ReadWrite | Self::Both => SourceOfTruth::Both,
        }
    }

    /// Whether it takes items from carrier, after carrier stored them.
    pub(super) fn exports(self) -> bool {
        matches!(self, Self::Backup | Self::Both)
    }
}

/// How carrier authenticates to the git host.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthKind {
    /// Not at all.
    #[default]
    None,
    /// HTTPS with a token.
    Token,
    /// A deploy key.
    Ssh,
    /// Carrier's GitHub App: a token for this one repository, made for each
    /// sync. Nothing secret is stored.
    GithubApp,
}

/// A stored secret, never plain.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RepoSecret {
    /// Ciphertext, or a reference to the secret store.
    #[serde(flatten)]
    pub stored: StoredSecret,
    /// Name of a backend config value.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub from_config: String,
    /// Nonce a webhook secret is derived with from the deployment's.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub derived: String,
}

/// Credentials of a repository.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RepoAuth {
    /// Which of the fields count.
    pub kind: AuthKind,
    /// For a token; `x-access-token` when unset.
    pub username: Option<String>,
    /// The token.
    pub token: Option<RepoSecret>,
    /// The deploy key.
    pub private_key: Option<RepoSecret>,
    /// The server's host key lines.
    pub known_hosts: Option<String>,
}

/// A file that could not be used.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoProblem {
    /// Its path in the repository.
    pub path: String,
    /// Why.
    pub error: String,
}

/// Where a repository's sync stands.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncState {
    /// Not synced yet.
    #[default]
    Never,
    /// The last sync worked; files may still have problems.
    Ok,
    /// The last sync failed.
    Error,
    /// In progress.
    Syncing,
}

/// An item that waits for a person.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ItemProblem {
    /// `agent`, `workflow` or `script`.
    pub kind: String,
    /// Its id.
    pub id: String,
    /// Its file.
    pub path: String,
    /// What is wrong.
    pub reason: String,
}

/// Deletions that wait for an administrator, as `kind:id`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct HeldDeletions {
    /// Gone from carrier, still in git.
    pub in_git: Vec<String>,
    /// Gone from git, still in carrier.
    pub in_carrier: Vec<String>,
}

/// Outcome of the last sync.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RepoStatus {
    /// Where it stands.
    pub state: SyncState,
    /// The commit carrier's items come from.
    pub commit: Option<String>,
    /// When it was tried last.
    pub synced_at: Option<DateTime<Utc>>,
    /// Why the last sync failed.
    pub error: Option<String>,
    /// Items by kind: `agents`, `workflows`, `pools`, `runners`.
    pub counts: BTreeMap<String, u32>,
    /// Files that could not be used.
    pub problems: Vec<RepoProblem>,
    /// Changes in carrier that are not in git yet.
    pub pending: u32,
    /// Changes in git that carrier replaced.
    pub warnings: Vec<RepoProblem>,
    /// Items that were changed on both sides.
    pub conflicts: Vec<ItemProblem>,
    /// Items that are kept out of git, e.g. because of a credential in them.
    pub blocked: Vec<ItemProblem>,
    /// Too many deletions at once.
    pub held_deletions: HeldDeletions,
}

/// A machine a trusted repository lets in by its device key.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RunnerKey {
    /// The runner's name.
    pub name: String,
    /// RFC 7638 thumbprint of its device key.
    pub thumbprint: String,
    /// The id it has or gets.
    pub runner_id: String,
    /// The file that lists it.
    pub path: String,
    /// Git blob id of that file.
    pub blob: String,
    /// Labels.
    pub labels: BTreeMap<String, String>,
    /// Most runs at once, by agent.
    pub agent_concurrency: BTreeMap<String, u32>,
}

fn yes() -> bool {
    true
}

/// A connected repository.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DefinitionRepo {
    /// A slug.
    pub id: String,
    /// Display name.
    #[serde(default)]
    pub name: String,
    /// `https://`, `ssh://` or `git@host:path`.
    pub url: String,
    /// Branch, tag or commit.
    #[serde(rename = "ref", default = "DefinitionRepo::default_ref")]
    pub git_ref: String,
    /// Folder with the definitions; empty = the root.
    #[serde(default)]
    pub path: String,
    /// Whether edits are pushed.
    #[serde(default)]
    pub mode: RepoMode,
    /// What every item becomes, whatever its file says.
    #[serde(default)]
    pub visibility: Visibility,
    /// With visibility `team`.
    #[serde(default)]
    pub team_id: Option<String>,
    /// With visibility `private`.
    #[serde(default)]
    pub owner_id: Option<String>,
    /// Display name of the owner.
    #[serde(default)]
    pub owner_name: Option<String>,
    /// May bring what executes code or widens access.
    #[serde(default)]
    pub trusted: bool,
    /// Delete items whose file is gone, instead of detaching them.
    #[serde(default = "yes")]
    pub prune: bool,
    /// Synced at all.
    #[serde(default = "yes")]
    pub enabled: bool,
    /// Longest time between two fetches.
    #[serde(default = "DefinitionRepo::default_interval")]
    pub poll_interval_s: u64,
    /// Credentials.
    #[serde(default)]
    pub auth: RepoAuth,
    /// Signs push notifications.
    #[serde(default)]
    pub webhook_secret: Option<RepoSecret>,
    /// Outcome of the last sync.
    #[serde(default)]
    pub status: RepoStatus,
    /// The machines the last good commit lists.
    #[serde(default)]
    pub runner_keys: Vec<RunnerKey>,
    /// Held deletions an administrator has allowed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub confirmed_deletions: Vec<String>,
    /// The admin who added it.
    #[serde(default)]
    pub created_by: Option<String>,
    /// When it was added.
    #[serde(default)]
    pub created_at: Option<DateTime<Utc>>,
    /// When its settings changed.
    #[serde(default)]
    pub updated_at: Option<DateTime<Utc>>,
    /// Counts changes, so that a sync and an admin do not undo each other's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) revision: Option<u64>,
}

impl Document for DefinitionRepo {
    const COLLECTION: &'static str = "definition_repos";
    const KIND: &'static str = "definition repository";
    fn id(&self) -> &str {
        &self.id
    }
}

impl DefinitionRepo {
    pub(super) fn default_ref() -> String {
        "main".into()
    }

    pub(super) const fn default_interval() -> u64 {
        300
    }

    /// Name to show.
    pub fn title(&self) -> &str {
        if self.name.is_empty() {
            &self.id
        } else {
            &self.name
        }
    }

    /// Who sees and owns every item.
    pub(super) fn ownership(&self) -> Ownership {
        let private = self.visibility == Visibility::Private;
        Ownership {
            visibility: self.visibility,
            team_id: self.team_id.clone().filter(|_| self.visibility == Visibility::Team),
            owner_id: self.owner_id.clone().filter(|_| private),
            owner_name: self.owner_name.clone().filter(|_| private),
            grants: Vec::new(),
        }
    }

    /// The mark of an item that comes from `path`.
    pub(super) fn source(&self, path: &str, commit: &str, blob: &str) -> ItemSource {
        ItemSource {
            repo_id: self.id.clone(),
            repo_name: self.title().to_owned(),
            path: path.to_owned(),
            commit: commit.to_owned(),
            mode: self.mode.name().to_owned(),
            blob: blob.to_owned(),
        }
    }
}
