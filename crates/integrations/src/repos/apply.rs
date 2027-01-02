//! Bring carrier's items in step with one commit.
//!
//! The items' ownership comes from the repository, not from a caller. Only
//! items that came from the same repository are changed.

mod pools;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use async_trait::async_trait;
use carrier_agents::model::{Runner, RuntimePool};
use carrier_auth::access::{operation_denied, Catalog, Resource, Scoped};
use carrier_auth::visibility::granted;
use carrier_core::model::{
    AgentDefinition, Caller, Document, GranteeType, ItemSource, Owned, ResourceKind, Visibility, WorkflowDefinition,
};
use carrier_core::ports::{Repository, Versioned};
use carrier_core::{json, Error, Result};
use carrier_steps::scripts::ScriptDefinition;
use carrier_workflow::definition::Definitions as Preparation;
use chrono::Utc;

use super::document::{canonical, digest, RepoItem, Sourced};
use super::model::{DefinitionRepo, RepoProblem, RunnerKey};
use super::parser::{runner_id, Definitions, Parsed, RunnerSpec};
use super::record::key;
use super::restore::Restoring;
use crate::shared::json::cut;

/// Lost races before [`edit`] gives up.
const MAX_RACES: u32 = 20;

/// What else has to happen when a sync changed an item.
#[async_trait]
pub trait ItemFollower: Send + Sync {
    /// Its triggers may have changed: schedules, subscriptions.
    async fn workflow_saved(&self, workflow: &WorkflowDefinition);
    /// An item is deleted. A workflow has triggers to stop, an agent leaves its
    /// pools, a runner's connection is to be closed.
    async fn deleted(&self, kind: ResourceKind, id: &str);
}

/// The unfiltered items of the deployment and the checks for saving them.
#[derive(Clone)]
pub struct Items {
    /// Agents.
    pub agents: Arc<dyn Repository<AgentDefinition>>,
    /// Library scripts.
    pub scripts: Arc<dyn Repository<ScriptDefinition>>,
    /// Workflows.
    pub workflows: Arc<dyn Repository<WorkflowDefinition>>,
    /// Runtime pools.
    pub pools: Arc<dyn Repository<RuntimePool>>,
    /// Connected machines.
    pub runners: Arc<dyn Repository<Runner>>,
    /// What an item may refer to.
    pub catalog: Arc<Catalog>,
    /// The checks every workflow goes through.
    pub preparation: Preparation,
    /// Told about changes.
    pub follower: Arc<dyn ItemFollower>,
}

/// What a sync did.
#[derive(Debug, Default)]
pub(super) struct Outcome {
    pub counts: BTreeMap<String, u32>,
    pub problems: Vec<RepoProblem>,
    pub runner_keys: Vec<RunnerKey>,
    /// `kind:id`, with `:deleted`, `:detached` or `:revoked`.
    pub changed: Vec<String>,
}

impl Outcome {
    pub fn problem(&mut self, path: &str, error: impl Into<String>) {
        self.problems.push(RepoProblem { path: path.to_owned(), error: error.into() });
    }

    pub fn failed(&self, path: &str) -> bool {
        self.problems.iter().any(|problem| problem.path == path)
    }

    fn count<T>(&mut self, kind: &str, parsed: &[Parsed<T>]) {
        let good = parsed.iter().filter(|p| !self.failed(&p.path)).count();
        self.counts.insert(kind.to_owned(), u32::try_from(good).unwrap_or(u32::MAX));
    }
}

/// Change a stored document without losing anybody else's change: `change` runs
/// again on the newer one when someone was faster. `None` when it is gone.
///
/// A `revision`, where the document has one, is counted up for writers that
/// compare only that.
pub(super) async fn edit<T: Document>(
    repository: &dyn Repository<T>,
    id: &str,
    mut change: impl FnMut(&mut T) + Send,
) -> Result<Option<T>> {
    for _ in 0..MAX_RACES {
        let Some(Versioned { mut item, version }) = repository.get_versioned(id).await? else { return Ok(None) };
        change(&mut item);
        let mut fields = serde_json::to_value(&item).map_err(Error::internal)?;
        fields["revision"] = json!(fields["revision"].as_u64().unwrap_or_default() + 1);
        let item = serde_json::from_value(fields).map_err(Error::internal)?;
        if repository.replace_version(&item, &version).await? {
            return Ok(Some(item));
        }
    }
    Err(too_many_races::<T>(id))
}

fn too_many_races<T: Document>(id: &str) -> Error {
    Error::Conflict(format!("{} '{id}' is changed by too many writers, try again", T::KIND))
}

/// Short names, as they appear in a sync's report.
fn kind_of<T: Owned>() -> &'static str {
    match T::RESOURCE {
        ResourceKind::Pool => "pool",
        other => other.label(),
    }
}

fn mine<T: Sourced>(item: &T, repo: &DefinitionRepo) -> bool {
    item.source().is_some_and(|source| source.repo_id == repo.id)
}

/// The path of the file an item comes from.
fn path_of<T: Sourced>(item: &T) -> &str {
    item.source().map_or("", |source| &source.path)
}

/// What a pass does with items that are stored already.
#[derive(Clone, Copy)]
pub(super) enum Rule<'a> {
    /// Git is right about the items that came from it; others are left alone.
    Git,
    /// The caller decided about each item on the version with this digest, by
    /// key; `None`: there was none. Any other version is left alone.
    TwoWay(&'a BTreeMap<String, Option<String>>),
    /// An administrator asked for these.
    Restore(&'a Restoring),
}

/// One sync.
pub(super) struct Pass<'a> {
    pub repo: &'a DefinitionRepo,
    pub commit: &'a str,
    pub items: &'a Items,
    pub rule: Rule<'a>,
    pub out: Outcome,
}

/// Apply everything `commit` defines.
pub(super) async fn apply(repo: &DefinitionRepo, commit: &str, parsed: Definitions, items: &Items) -> Result<Outcome> {
    let Definitions { mut agents, scripts, workflows, pools, runners, problems } = parsed;
    let mut pass = Pass { repo, commit, items, rule: Rule::Git, out: Outcome { problems, ..Outcome::default() } };
    pass.machines(&runners, &mut agents).await?;
    // Each kind may use the ones before it.
    pass.definitions(&items.agents, &agents).await?;
    pass.pools(&pools).await?;
    pass.definitions(&items.scripts, &scripts).await?;
    pass.definitions(&items.workflows, &workflows).await?;
    pass.prune_runners().await?;
    pass.out.count("agents", &agents);
    pass.out.count("workflows", &workflows);
    if !scripts.is_empty() {
        pass.out.count("scripts", &scripts);
    }
    pass.out.count("pools", &pools);
    pass.out.count("runners", &runners);
    Ok(pass.out)
}

/// The repository goes away: delete or detach everything it brought.
pub(super) async fn remove_all(repo: &DefinitionRepo, items: &Items, keep_items: bool) -> Result<Vec<String>> {
    let mut pass = Pass { repo, commit: "", items, rule: Rule::Git, out: Outcome::default() };
    // Carrier has a say in these, and made some of them itself.
    let (none, delete) = (BTreeSet::new(), !keep_items && !repo.mode.exports());
    pass.prune(&items.workflows, &none, delete).await?;
    pass.prune(&items.scripts, &none, delete).await?;
    pass.prune(&items.pools, &none, delete).await?;
    pass.prune(&items.agents, &none, delete).await?;
    pass.prune(&items.runners, &none, delete).await?;
    Ok(pass.out.changed)
}

/// An item with the checks its kind needs before it is stored.
#[async_trait]
pub(super) trait Definition: RepoItem {
    async fn prepare(&mut self, items: &Items) -> Result<()>;
    async fn saved(&self, items: &Items);
}

#[async_trait]
impl Definition for AgentDefinition {
    async fn prepare(&mut self, _: &Items) -> Result<()> {
        Ok(())
    }
    async fn saved(&self, _: &Items) {}
}

#[async_trait]
impl Definition for ScriptDefinition {
    async fn prepare(&mut self, _: &Items) -> Result<()> {
        Ok(())
    }
    async fn saved(&self, _: &Items) {}
}

#[async_trait]
impl Definition for WorkflowDefinition {
    async fn prepare(&mut self, items: &Items) -> Result<()> {
        // What the repository may bring was decided by its `trusted` flag.
        items.preparation.prepare(&Caller::System, self).await
    }
    async fn saved(&self, items: &Items) {
        items.follower.workflow_saved(self).await;
    }
}

impl Pass<'_> {
    fn source<T>(&self, parsed: &Parsed<T>) -> ItemSource {
        self.repo.source(&parsed.path, self.commit, &parsed.blob)
    }

    /// The machines, and the agents on those that were connected before, which
    /// keep their ids.
    pub async fn machines(
        &mut self,
        runners: &[Parsed<RunnerSpec>],
        agents: &mut [Parsed<AgentDefinition>],
    ) -> Result<()> {
        let adopted = self.runners(runners).await?;
        for agent in agents {
            if let Some(id) = agent.item.runner_id.as_ref().and_then(|id| adopted.get(id)) {
                agent.item.runner_id = Some(id.clone());
            }
        }
        Ok(())
    }

    /// Revoke the machines that are not listed any more.
    pub async fn prune_runners(&mut self) -> Result<()> {
        let keep = self.out.runner_keys.iter().map(|key| key.runner_id.clone()).collect();
        self.prune(&self.items.runners, &keep, self.repo.prune).await
    }

    /// Whether `existing` stands in the way of the item in `path`.
    fn taken<T: Sourced>(&mut self, existing: Option<&T>, path: &str) -> bool {
        let Some(other) = existing.filter(|item| !mine(*item, self.repo)) else { return false };
        let owner = other.source().map_or("carrier", |source| &source.repo_name);
        let message = format!("{} '{}' already exists (from {owner}); not overwritten", kind_of::<T>(), other.id());
        self.out.problem(path, message);
        true
    }

    /// Record the machines the repository lets in and take over those that are
    /// connected already. Returns the ids these have, by the id the files gave
    /// them.
    async fn runners(&mut self, parsed: &[Parsed<RunnerSpec>]) -> Result<BTreeMap<String, String>> {
        let connected = self.items.runners.list().await?;
        let mut adopted = BTreeMap::new();
        for file in parsed {
            let spec = &file.item;
            let planned = runner_id(&self.repo.id, &spec.name);
            let current = connected.iter().find(|r| r.device_key_thumbprint.as_ref() == Some(&spec.thumbprint));
            if let Some(why) = current.and_then(|runner| self.refuses_adoption(runner)) {
                self.out.problem(&file.path, why);
                continue;
            }
            let id = current.map_or_else(|| planned.clone(), |runner| runner.id.clone());
            if let Some(runner) = current {
                self.adopt(runner, file).await?;
                adopted.insert(planned, id.clone());
            }
            self.out.runner_keys.push(RunnerKey {
                name: spec.name.clone(),
                thumbprint: spec.thumbprint.clone(),
                runner_id: id,
                path: file.path.clone(),
                blob: file.blob.clone(),
                labels: spec.labels.clone(),
                agent_concurrency: spec.agent_concurrency.clone(),
            });
        }
        Ok(adopted)
    }

    fn refuses_adoption(&self, runner: &Runner) -> Option<String> {
        if let Some(source) = &runner.source {
            let other = source.repo_id != self.repo.id;
            return other.then(|| format!("this machine is already managed by repository '{}'", source.repo_name));
        }
        // Someone else's machine: a public key is no proof of consent.
        let owner = &runner.ownership.owner_id;
        let theirs = owner.is_some() && *owner != self.repo.created_by;
        theirs.then(|| {
            let name = runner.ownership.owner_name.as_deref().unwrap_or("another user");
            format!(
                "this machine is already enrolled by {name}; they must remove it before the repository can manage it"
            )
        })
    }

    async fn adopt(&mut self, runner: &Runner, file: &Parsed<RunnerSpec>) -> Result<()> {
        let mut ownership = self.repo.ownership();
        ownership.grants.clone_from(&runner.ownership.grants);
        let source = Some(self.source(file));
        let describe = |runner: &mut Runner| {
            runner.name.clone_from(&file.item.name);
            runner.labels.clone_from(&file.item.labels);
            runner.agent_concurrency.clone_from(&file.item.agent_concurrency);
            runner.source.clone_from(&source);
            runner.ownership.clone_from(&ownership);
        };
        let mut described = runner.clone();
        describe(&mut described);
        if described != *runner {
            edit(&*self.items.runners, &runner.id, describe).await?;
            self.out.changed.push(format!("runner:{}", runner.id));
        }
        Ok(())
    }

    /// Store every definition of one kind and remove those whose file is gone.
    async fn definitions<T: Definition>(
        &mut self,
        repository: &Arc<dyn Repository<T>>,
        parsed: &[Parsed<T>],
    ) -> Result<()> {
        self.store(repository, parsed).await?;
        let wanted = parsed.iter().map(|file| file.item.id().to_owned()).collect();
        self.prune(repository, &wanted, self.repo.prune).await
    }

    /// Store every definition of one kind.
    pub async fn store<T: Definition>(
        &mut self,
        repository: &Arc<dyn Repository<T>>,
        parsed: &[Parsed<T>],
    ) -> Result<()> {
        // They may refer to each other in any order, so whatever fails is
        // tried again as long as others succeed.
        let mut waiting: Vec<&Parsed<T>> = parsed.iter().collect();
        loop {
            let (before, mut failed) = (waiting.len(), Vec::new());
            for file in waiting {
                if let Err(error) = self.save(repository, file).await {
                    failed.push((file, error));
                }
            }
            if failed.is_empty() || failed.len() == before {
                for (file, error) in failed {
                    let id = file.item.id();
                    tracing::warn!(repository = self.repo.id, kind = kind_of::<T>(), id, %error, "item not synced");
                    let what = match &error {
                        Error::Invalid(_) | Error::Forbidden(_) | Error::BadRequest(_) => "refused",
                        _ => "could not be saved",
                    };
                    self.out.problem(&file.path, format!("{what}: {}", cut(&error.to_string(), 300)));
                }
                break;
            }
            waiting = failed.into_iter().map(|(file, _)| file).collect();
        }
        Ok(())
    }

    /// Whether the rule lets the file replace what is stored.
    fn may_replace<T: Definition>(&mut self, existing: Option<&T>, file: &Parsed<T>) -> Result<bool> {
        let Rule::TwoWay(expected) = self.rule else {
            return Ok(matches!(self.rule, Rule::Restore(_)) || !self.taken(existing, &file.path));
        };
        let now = existing.map(|item| digest(item, self.repo.mode)).transpose()?;
        let same = expected.get(&key(T::RESOURCE, file.item.id())) == Some(&now);
        if !same {
            self.out.problem(&file.path, "changed in carrier at the same moment; compared again with the next sync");
        }
        Ok(same)
    }

    /// `file` as it is to be stored over `existing`.
    fn merged<T: Definition>(&self, existing: Option<&T>, file: &Parsed<T>) -> T {
        let mut item = file.item.clone();
        item.set_source(Some(self.source(file)));
        *item.ownership_mut() = self.repo.ownership();
        if let Some(stored) = existing {
            item.keep_local(stored);
            item.ownership_mut().grants.clone_from(&stored.ownership().grants);
        }
        match (self.rule, existing) {
            (Rule::Git, _) | (Rule::TwoWay(_), None) => {}
            // Who sees it was decided in carrier.
            (Rule::TwoWay(_), Some(stored)) => item.ownership_mut().clone_from(stored.ownership()),
            (Rule::Restore(_), Some(stored)) => {
                item.ownership_mut().clone_from(stored.ownership());
                item.set_source(stored.source().cloned());
            }
            (Rule::Restore(restoring), None) => {
                item.set_source(None);
                *item.ownership_mut() = restoring.ownership(&file.file);
                item.restore_local(&file.file, restoring.enable);
            }
        }
        item
    }

    async fn save<T: Definition>(&mut self, repository: &Arc<dyn Repository<T>>, file: &Parsed<T>) -> Result<()> {
        for _ in 0..MAX_RACES {
            if self.save_over(repository, file).await? {
                return Ok(());
            }
        }
        Err(too_many_races::<T>(file.item.id()))
    }

    /// Decided on the version that is stored now; false when that was replaced
    /// before the result could be.
    async fn save_over<T: Definition>(
        &mut self,
        repository: &Arc<dyn Repository<T>>,
        file: &Parsed<T>,
    ) -> Result<bool> {
        let (existing, version) = match repository.get_versioned(file.item.id()).await? {
            Some(Versioned { item, version }) => (Some(item), version),
            None => {
                file.item.check_new_id()?;
                (None, json!(null))
            }
        };
        if !self.may_replace(existing.as_ref(), file)? {
            return Ok(true);
        }
        let mut item = self.merged(existing.as_ref(), file);
        self.check_references(&item).await?;
        if let Some(stored) = &existing {
            if item.ownership() == stored.ownership() && canonical(&item)? == canonical(stored)? {
                if item.source() == stored.source() {
                    return Ok(true);
                }
                // Another file of the commit changed.
                let mut stored = stored.clone();
                stored.set_source(item.source().cloned());
                return repository.replace_version(&stored, &version).await;
            }
        }
        item.prepare(self.items).await?;
        item.stamp(existing.as_ref(), Utc::now());
        let written = match existing {
            Some(_) => repository.replace_version(&item, &version).await?,
            None => match repository.insert(&item).await {
                Err(Error::Conflict(_)) => false,
                inserted => inserted.map(|()| true)?,
            },
        };
        if written {
            item.saved(self.items).await;
            self.out.changed.push(format!("{}:{}", kind_of::<T>(), item.id()));
        }
        Ok(written)
    }

    /// The rule for every save: an item uses only what is at least as widely
    /// visible, or granted to it.
    async fn check_references<T: Owned>(&self, item: &T) -> Result<()> {
        let user = Resource::of(item);
        let own = item.ownership();
        let owner = own.owner_id.as_deref().filter(|_| own.visibility == Visibility::Private);
        for reference in &user.references {
            if reference.kind == user.kind && reference.id == user.id {
                continue;
            }
            // One to nothing is reported when it is used.
            let Some(used) = self.items.catalog.get(reference.kind, &reference.id).await? else { continue };
            let Some(problem) = self.items.catalog.scope_violation(&user, &used).await? else { continue };
            let to_workflow = (user.kind == ResourceKind::Workflow)
                .then(|| granted(&used.ownership, GranteeType::Workflow, &user.id))
                .flatten();
            let to_owner = owner.and_then(|owner| granted(&used.ownership, GranteeType::User, owner));
            let denied = match to_workflow.max(to_owner) {
                None => Some(problem),
                access => reference.operations.iter().find_map(|o| operation_denied(&used, o, access)),
            };
            if let Some(why) = denied {
                return Err(Error::Invalid(why));
            }
        }
        Ok(())
    }

    /// Delete an item whose file is gone, with the grants a workflow was given.
    pub async fn delete<T: Sourced>(&mut self, repository: &Arc<dyn Repository<T>>, id: &str) -> Result<()> {
        let scoped = Scoped::new(Arc::clone(repository), Arc::clone(&self.items.catalog));
        match scoped.delete(&Caller::System, id).await {
            Err(Error::NotFound(_)) => {}
            other => other?,
        }
        self.items.follower.deleted(T::RESOURCE, id).await;
        Ok(())
    }

    /// Delete, or turn into ordinary items, those of this repository that are
    /// not `wanted`.
    async fn prune<T: Sourced>(
        &mut self,
        repository: &Arc<dyn Repository<T>>,
        wanted: &BTreeSet<String>,
        delete: bool,
    ) -> Result<()> {
        for item in repository.list().await? {
            // A file that is there but broken keeps its last good version.
            if !mine(&item, self.repo) || wanted.contains(item.id()) || self.out.failed(path_of(&item)) {
                continue;
            }
            let how = if delete {
                self.delete(repository, item.id()).await?;
                if T::RESOURCE == ResourceKind::Runner {
                    "revoked"
                } else {
                    "deleted"
                }
            } else {
                edit(&**repository, item.id(), |item| item.set_source(None)).await?;
                "detached"
            };
            self.out.changed.push(format!("{}:{}:{how}", kind_of::<T>(), item.id()));
        }
        Ok(())
    }
}
