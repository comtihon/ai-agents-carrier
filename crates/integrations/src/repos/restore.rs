//! Bringing items back from a backup. Only on an administrator's word, and only
//! what they chose from the preview.

use std::collections::{BTreeMap, BTreeSet};

use carrier_auth::visibility::require_super_admin;
use carrier_core::model::{AgentDefinition, Caller, Owned, Ownership, Visibility, WorkflowDefinition};
use carrier_core::{Error, Object, Result, Value};
use carrier_steps::scripts::ScriptDefinition;
use chrono::Utc;
use serde::{Deserialize, Serialize};

use super::apply::{Definition, Outcome, Pass, Rule};
use super::document::canonical;
use super::git::{Limits, Session};
use super::model::{DefinitionRepo, RepoMode, RepoProblem};
use super::parser::{self, Definitions, Origin, Parsed};
use super::record::{key, ItemRecord};
use super::service::DefinitionRepos;

/// How items are restored that carrier does not have any more.
pub(super) struct Restoring {
    /// Switch on the workflows that were on.
    pub enable: bool,
    /// The administrator, who owns them.
    owner: Ownership,
    /// Those there are.
    teams: BTreeSet<String>,
}

impl Restoring {
    /// As the file says. Where its team is gone, nobody but the administrator
    /// sees the item.
    pub fn ownership(&self, file: &Object) -> Ownership {
        let text = |name: &str| file.get(name).and_then(Value::as_str);
        let team = text("team_id").filter(|team| self.teams.contains(*team));
        let (visibility, team_id) = match (text("visibility"), team) {
            (Some("public"), _) => (Visibility::Public, None),
            (Some("team"), Some(team)) => (Visibility::Team, Some(team.to_owned())),
            _ => (Visibility::Private, None),
        };
        Ownership { visibility, team_id, ..self.owner.clone() }
    }
}

/// What restoring an item would do.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RestoreAction {
    /// Carrier does not have it.
    Create,
    /// Carrier has another version.
    Replace,
    /// Carrier has the same.
    Same,
    /// It cannot be restored.
    Blocked,
}

/// One file of the backup.
#[derive(Debug, Clone, Serialize)]
pub struct RestoreItem {
    /// `agent`, `workflow` or `script`; empty when the file cannot be read.
    pub kind: String,
    /// Its id.
    pub id: String,
    /// Display name.
    pub name: String,
    /// Its file.
    pub path: String,
    /// What would happen.
    pub action: RestoreAction,
    /// Why it is blocked.
    pub reason: Option<String>,
    /// A workflow that was on when it was backed up.
    pub was_enabled: bool,
}

/// What a backup holds, compared with carrier.
#[derive(Debug, Clone, Serialize)]
pub struct RestorePreview {
    /// The commit it was read from.
    pub commit: String,
    /// Every file.
    pub items: Vec<RestoreItem>,
}

/// Body of `POST /definition-repos/{id}/restore`.
#[derive(Debug, Clone, Deserialize)]
pub struct RestoreRequest {
    /// From the preview.
    pub commit: String,
    /// `kind:id`.
    pub items: Vec<String>,
    /// Also switch on workflows that were on.
    #[serde(default)]
    pub enable_workflows: bool,
}

/// What was restored.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Restored {
    /// `kind:id`.
    pub restored: Vec<String>,
    /// Files that could not be.
    pub failed: Vec<RepoProblem>,
}

fn compare<T: Definition>(files: &[Parsed<T>], stored: &[T], preview: &mut Vec<RestoreItem>) -> Result<()> {
    for file in files {
        let current = stored.iter().find(|item| item.id() == file.item.id());
        let source = current.and_then(|item| item.source());
        let (action, reason) = match current {
            None => match file.item.check_new_id() {
                Ok(()) => (RestoreAction::Create, None),
                Err(why) => (RestoreAction::Blocked, Some(why.to_string())),
            },
            Some(item) if item.shipped() => (RestoreAction::Blocked, Some("comes with carrier".to_owned())),
            Some(_) if source.is_some() => {
                let from = source.map_or("", |source| &source.repo_name);
                (RestoreAction::Blocked, Some(format!("belongs to repository '{from}'")))
            }
            Some(item) if canonical(item)? == canonical(&file.item)? => (RestoreAction::Same, None),
            Some(_) => (RestoreAction::Replace, None),
        };
        preview.push(RestoreItem {
            kind: T::RESOURCE.label().into(),
            id: file.item.id().into(),
            name: file.item.name().into(),
            path: file.path.clone(),
            action,
            reason,
            was_enabled: file.file.get("enabled") == Some(&Value::Bool(true)),
        });
    }
    Ok(())
}

impl DefinitionRepos {
    async fn backup(&self, caller: &Caller, id: &str) -> Result<DefinitionRepo> {
        require_super_admin(caller, "restore from a repository")?;
        let repo = self.find(id).await?;
        if repo.mode != RepoMode::Backup {
            return Err(Error::Conflict(format!(
                "repository '{}' is not a backup: its items are synced, not restored",
                repo.title()
            )));
        }
        Ok(repo)
    }

    async fn read_backup(&self, repo: &DefinitionRepo) -> Result<(Session, String, Definitions)> {
        let session = self.open(repo).await?;
        let commit = session.head(&repo.git_ref).await?;
        let commit = commit.ok_or_else(|| Error::Conflict("the repository is empty".into()))?;
        let (files, unread) = session.snapshot(&commit, &repo.path, &parser::SUFFIXES, Limits::EXPORT).await?;
        let mut parsed = parser::parse(repo, &files, &Origin { backup: true, ..Origin::default() });
        parsed.problems.splice(..0, unread);
        Ok((session, commit, parsed))
    }

    /// What can be restored. Changes nothing.
    pub async fn restore_preview(&self, caller: &Caller, id: &str) -> Result<RestorePreview> {
        let repo = self.backup(caller, id).await?;
        let (_, commit, parsed) = self.read_backup(&repo).await?;
        self.compared(commit, &parsed).await
    }

    async fn compared(&self, commit: String, parsed: &Definitions) -> Result<RestorePreview> {
        let mut items = Vec::new();
        compare(&parsed.agents, &self.items.agents.list().await?, &mut items)?;
        compare(&parsed.scripts, &self.items.scripts.list().await?, &mut items)?;
        compare(&parsed.workflows, &self.items.workflows.list().await?, &mut items)?;
        items.extend(parsed.problems.iter().map(|problem| RestoreItem {
            kind: String::new(),
            id: String::new(),
            name: String::new(),
            path: problem.path.clone(),
            action: RestoreAction::Blocked,
            reason: Some(problem.error.clone()),
            was_enabled: false,
        }));
        Ok(RestorePreview { commit, items })
    }

    /// Restore the chosen items. Workflows come back switched off, so that
    /// nothing starts by surprise, unless asked otherwise.
    pub async fn restore(&self, caller: &Caller, id: &str, request: &RestoreRequest) -> Result<Restored> {
        let repo = self.backup(caller, id).await?;
        let Some(lock) = self.lock(id).await? else {
            return Err(Error::Conflict("the repository is syncing; try again in a moment".into()));
        };
        let restored = self.restore_locked(&repo, caller, request).await;
        self.unlock(lock).await;
        restored
    }

    async fn restore_locked(
        &self,
        repo: &DefinitionRepo,
        caller: &Caller,
        request: &RestoreRequest,
    ) -> Result<Restored> {
        let (_session, commit, mut parsed) = self.read_backup(repo).await?;
        if commit != request.commit {
            return Err(Error::Conflict("the backup changed since the preview; look at it again".into()));
        }
        let preview = self.compared(commit.clone(), &parsed).await?.items;
        let possible: BTreeMap<String, &RestoreItem> = preview
            .iter()
            .filter(|item| matches!(item.action, RestoreAction::Create | RestoreAction::Replace))
            .map(|item| (format!("{}:{}", item.kind, item.id), item))
            .collect();
        let chosen: BTreeSet<&String> = request.items.iter().filter(|key| possible.contains_key(*key)).collect();
        parsed.agents.retain(|file| chosen.contains(&key(AgentDefinition::RESOURCE, &file.item.id)));
        parsed.scripts.retain(|file| chosen.contains(&key(ScriptDefinition::RESOURCE, &file.item.id)));
        parsed.workflows.retain(|file| chosen.contains(&key(WorkflowDefinition::RESOURCE, &file.item.id)));

        let by = caller.subject();
        let restoring = Restoring {
            enable: request.enable_workflows,
            owner: Ownership {
                owner_id: by.map(|subject| subject.id.clone()),
                owner_name: by.and_then(|subject| subject.name.clone()),
                ..Ownership::default()
            },
            teams: self.teams.list().await?.into_iter().map(|team| team.id).collect(),
        };
        let items = &self.items;
        let rule = Rule::Restore(&restoring);
        let mut pass = Pass { repo, commit: &commit, items, rule, out: Outcome::default() };
        pass.store(&items.agents, &parsed.agents).await?;
        pass.store(&items.scripts, &parsed.scripts).await?;
        pass.store(&items.workflows, &parsed.workflows).await?;
        let failed = pass.out.problems;

        let mut restored = Vec::new();
        for key in chosen {
            let item = possible[key];
            if failed.iter().any(|problem| problem.path == item.path) {
                continue;
            }
            let record = ItemRecord {
                id: key.clone(),
                repo_id: repo.id.clone(),
                path: item.path.clone(),
                digest: self.stored_digest(key, repo.mode).await?,
                blob: self.blob_in(&parsed, key),
                commit: Some(commit.clone()),
                synced_at: Some(Utc::now()),
                trouble: None,
            };
            self.records.put(&record).await?;
            restored.push(key.clone());
        }
        let who = by.map_or("system", |subject| subject.id.as_str());
        tracing::info!(repository = repo.id, by = who, items = restored.len(), "items restored from a backup");
        Ok(Restored { restored, failed })
    }

    fn blob_in(&self, parsed: &Definitions, wanted: &str) -> Option<String> {
        fn of<T: Owned>(files: &[Parsed<T>], wanted: &str) -> Option<String> {
            files.iter().find(|file| key(T::RESOURCE, file.item.id()) == wanted).map(|file| file.blob.clone())
        }
        of(&parsed.agents, wanted).or_else(|| of(&parsed.scripts, wanted)).or_else(|| of(&parsed.workflows, wanted))
    }
}
