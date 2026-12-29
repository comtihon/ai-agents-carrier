//! One sync of a repository that takes items from carrier.
//!
//! Every item has a record of the version both sides last agreed on. What
//! differs from it was changed since: on one side, the other follows; on both,
//! a two-way repository has a conflict, which only a person resolves, and a
//! backup is brought back in line with carrier. Nothing here depends on having
//! been told of a change, so one that could not be exported is found again.

mod plan;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use carrier_core::model::{AgentDefinition, Document, ItemSource, Owned, WorkflowDefinition};
use carrier_core::ports::Repository;
use carrier_core::{Error, Result};
use carrier_steps::scripts::ScriptDefinition;
use chrono::Utc;

use self::plan::{Plan, Remote};
use super::apply::{edit, Outcome, Pass, Rule};
use super::document::{digest, RepoItem, Sourced};
use super::export::Export;
use super::git::{Limits, Session};
use super::local::Side;
use super::model::{DefinitionRepo, ItemProblem, RepoMode, RepoProblem, RepoStatus, RunnerKey};
use super::parser::{self, Definitions, Origin, Parsed};
use super::record::{key, split, ItemRecord, Trouble, TroubleKind};
use super::service::{DefinitionRepos, MAX_PROBLEMS};

/// Warnings that are kept for the administrator to see.
const MAX_WARNINGS: usize = 20;

/// `mark` one item as coming from `source`.
async fn mark_one<T: Sourced>(stored: &Arc<dyn Repository<T>>, id: &str, source: Option<&ItemSource>) -> Result<()> {
    if stored.get(id).await?.is_some_and(|item| item.source() != source) {
        edit(&**stored, id, |item| item.set_source(source.cloned())).await?;
    }
    Ok(())
}

async fn digest_one<T: RepoItem>(stored: &Arc<dyn Repository<T>>, id: &str, mode: RepoMode) -> Result<Option<String>> {
    stored.get(id).await?.map(|item| digest(&item, mode)).transpose()
}

impl DefinitionRepos {
    /// Say where an item comes from now; nothing when it is gone.
    pub(super) async fn mark(&self, key: &str, source: Option<&ItemSource>) -> Result<()> {
        match split(key) {
            ("agent", id) => mark_one(&self.items.agents, id, source).await,
            ("script", id) => mark_one(&self.items.scripts, id, source).await,
            (_, id) => mark_one(&self.items.workflows, id, source).await,
        }
    }

    /// The item as it is stored now. An item that cannot be read is an error,
    /// not a missing one.
    pub(super) async fn stored_digest(&self, key: &str, mode: RepoMode) -> Result<Option<String>> {
        match split(key) {
            ("agent", id) => digest_one(&self.items.agents, id, mode).await,
            ("script", id) => digest_one(&self.items.scripts, id, mode).await,
            (_, id) => digest_one(&self.items.workflows, id, mode).await,
        }
    }

    /// Pools and machines are not backed up, so nothing manages them any more.
    async fn release_machines(&self, repo: &DefinitionRepo) -> Result<()> {
        let ours = |source: Option<&ItemSource>| source.is_some_and(|source| source.repo_id == repo.id);
        for pool in self.items.pools.list().await?.iter().filter(|pool| ours(pool.source())) {
            mark_one(&self.items.pools, pool.id(), None).await?;
        }
        for runner in self.items.runners.list().await?.iter().filter(|runner| ours(runner.source())) {
            mark_one(&self.items.runners, runner.id(), None).await?;
        }
        Ok(())
    }

    pub(super) async fn side(&self, repo: &DefinitionRepo) -> Result<Side> {
        let (mut repos, records) = (self.repos.list().await?, self.records.list().await?);
        // Judged as given: its settings may have changed since.
        if let Some(stored) = repos.iter_mut().find(|stored| stored.id == repo.id) {
            stored.clone_from(repo);
        }
        Side::read(repo, &repos, records, &self.items).await
    }

    /// Fetch, compare and bring both sides in line. `status` gets what is known
    /// also when git cannot be reached.
    pub(super) async fn exchange(&self, repo: &DefinitionRepo, status: &mut RepoStatus) -> Result<Vec<RunnerKey>> {
        let side = self.side(repo).await?;
        status.pending = side.pending();
        let session = self.open(repo).await?;
        let head = session.head(&repo.git_ref).await?;
        let tree = match &head {
            Some(commit) => session.tree(commit, &repo.path).await?,
            None => BTreeMap::new(),
        };
        if repo.mode == RepoMode::Backup {
            self.release_machines(repo).await?;
        }
        let mut exchange = Exchange {
            service: self,
            repo,
            session,
            head,
            tree,
            side,
            remote: BTreeMap::new(),
            out: Outcome::default(),
        };
        let parsed = exchange.read_git().await?;
        exchange.run(parsed, status).await?;
        Ok(exchange.out.runner_keys)
    }
}

struct Exchange<'a> {
    service: &'a DefinitionRepos,
    repo: &'a DefinitionRepo,
    session: Session,
    head: Option<String>,
    /// Path → blob of everything in the folder.
    tree: BTreeMap<String, String>,
    side: Side,
    /// Two-way only: the items the files define.
    remote: BTreeMap<String, Remote>,
    out: Outcome,
}

impl Exchange<'_> {
    fn two_way(&self) -> bool {
        self.repo.mode == RepoMode::Both
    }

    fn commit(&self) -> String {
        self.head.clone().unwrap_or_default()
    }

    /// Parse the files of a two-way repository, and take over its machines and
    /// pools, which are only ever changed in git.
    async fn read_git(&mut self) -> Result<Definitions> {
        let (true, Some(commit)) = (self.two_way(), self.head.clone()) else { return Ok(Definitions::default()) };
        let (repo, items) = (self.repo, &self.service.items);
        let (files, unread) = self.session.snapshot(&commit, &repo.path, &parser::SUFFIXES, Limits::EXPORT).await?;
        let mut places = BTreeMap::new();
        for agent in items.agents.list().await? {
            if self.side.items.contains_key(&key(AgentDefinition::RESOURCE, &agent.id)) {
                places.insert(agent.id, (agent.runner_id, agent.pool_id));
            }
        }
        let mut parsed = parser::parse(repo, &files, &Origin { backup: false, places });
        parsed.problems.splice(..0, unread);
        // Carrier wrote these itself; whether they may be brought is only a
        // question once somebody changes them.
        let agreed: BTreeSet<(&String, &String)> =
            self.side.records.values().filter_map(|r| Some((&r.path, r.blob.as_ref()?))).collect();
        parsed.problems.retain(|p| self.tree.get(&p.path).is_none_or(|blob| !agreed.contains(&(&p.path, blob))));

        let out = Outcome { problems: std::mem::take(&mut parsed.problems), ..Outcome::default() };
        let mut pass = Pass { repo, commit: &commit, items, rule: Rule::Git, out };
        pass.machines(&parsed.runners, &mut parsed.agents).await?;
        self.out = pass.out;
        self.index(&parsed.agents)?;
        self.index(&parsed.scripts)?;
        self.index(&parsed.workflows)?;
        Ok(parsed)
    }

    fn index<T: RepoItem>(&mut self, files: &[Parsed<T>]) -> Result<()> {
        for file in files {
            let remote = Remote {
                path: file.path.clone(),
                blob: file.blob.clone(),
                digest: Some(digest(&file.item, self.repo.mode)?),
            };
            self.remote.insert(key(T::RESOURCE, file.item.id()), remote);
        }
        Ok(())
    }

    async fn run(&mut self, parsed: Definitions, status: &mut RepoStatus) -> Result<()> {
        let mut plans = self.plans().await?;
        status.held_deletions = self.hold(&mut plans);
        self.warn(&plans, status);
        self.import(parsed, &plans).await?;
        self.settle(&plans, status).await?;
        let export = Export { service: self.service, repo: self.repo, session: &self.session, side: &self.side };
        let commit = export.push(self.head.as_deref(), &self.changes(&plans)).await?;
        self.finish(&plans, commit.as_deref()).await?;

        let records =
            self.service.records.find([("repo_id".to_owned(), self.repo.id.clone().into())].into_iter().collect());
        let records = records.await?;
        for (name, kind) in [("agents", "agent"), ("scripts", "script"), ("workflows", "workflow")] {
            let count = records.iter().filter(|r| r.blob.is_some() && split(&r.id).0 == kind).count();
            self.out.counts.insert(name.into(), u32::try_from(count).unwrap_or(u32::MAX));
        }
        self.out.problems.truncate(MAX_PROBLEMS);
        status.commit = commit.or_else(|| self.head.clone());
        status.counts.clone_from(&self.out.counts);
        status.problems = std::mem::take(&mut self.out.problems);
        status.pending = self.service.side(self.repo).await?.pending();
        Ok(())
    }

    /// Say what a backup is about to undo in git.
    fn warn(&self, plans: &BTreeMap<String, Plan>, status: &mut RepoStatus) {
        if self.two_way() {
            return;
        }
        let when = Utc::now().format("%Y-%m-%d %H:%M UTC");
        let mut found = Vec::new();
        for (key, plan) in plans {
            let Plan::Write { path, .. } = plan else { continue };
            let agreed = self.side.records.get(key).and_then(|record| record.blob.as_ref());
            let now = self.tree.get(path);
            if now == agreed || (now.is_none() && agreed.is_none()) {
                continue;
            }
            let what = if now.is_some() { "changed" } else { "deleted" };
            let error = format!("{what} in git; replaced with carrier's version on {when}");
            found.push(RepoProblem { path: path.clone(), error });
        }
        found.append(&mut status.warnings);
        found.truncate(MAX_WARNINGS);
        status.warnings = found;
    }

    async fn import(&mut self, mut parsed: Definitions, plans: &BTreeMap<String, Plan>) -> Result<()> {
        if !self.two_way() || self.head.is_none() {
            return Ok(());
        }
        let wanted = |key: &str| plans.get(key) == Some(&Plan::Import);
        parsed.agents.retain(|file| wanted(&key(AgentDefinition::RESOURCE, &file.item.id)));
        parsed.scripts.retain(|file| wanted(&key(ScriptDefinition::RESOURCE, &file.item.id)));
        parsed.workflows.retain(|file| wanted(&key(WorkflowDefinition::RESOURCE, &file.item.id)));
        let expected = plans.keys().map(|key| (key.clone(), self.side.items.get(key).map(|item| item.digest.clone())));
        let expected: BTreeMap<String, Option<String>> = expected.collect();
        for (key, remote) in &self.remote {
            if self.side.withdrawn.contains_key(key) && !self.side.records.contains_key(key) {
                let (kind, id) = split(key);
                let message = format!("{kind} '{id}' already exists (from carrier); not overwritten");
                self.out.problem(&remote.path, message);
            }
        }
        let (commit, items) = (self.commit(), &self.service.items);
        let out = std::mem::take(&mut self.out);
        let mut pass = Pass { repo: self.repo, commit: &commit, items, rule: Rule::TwoWay(&expected), out };
        pass.store(&items.agents, &parsed.agents).await?;
        // As ever: pools and machines follow git.
        pass.rule = Rule::Git;
        pass.pools(&parsed.pools).await?;
        pass.rule = Rule::TwoWay(&expected);
        pass.store(&items.scripts, &parsed.scripts).await?;
        pass.store(&items.workflows, &parsed.workflows).await?;
        pass.rule = Rule::Git;
        pass.prune_runners().await?;
        self.out = pass.out;
        for (key, _) in plans.iter().filter(|(_, plan)| **plan == Plan::Delete) {
            self.delete(key).await?;
        }
        for (key, _) in plans.iter().filter(|(_, plan)| **plan == Plan::Import) {
            let Some(remote) = self.remote.get(key).filter(|remote| !self.out.failed(&remote.path)) else { continue };
            let digest = self.service.stored_digest(key, self.repo.mode).await?;
            self.agree(key, &remote.path, digest, Some(&remote.blob), &commit).await?;
        }
        Ok(())
    }

    /// The file of an item is gone from git.
    async fn delete(&mut self, key: &str) -> Result<()> {
        let (service, mode) = (self.service, self.repo.mode);
        let Some(item) = self.side.items.get(key) else { return Ok(()) };
        if service.stored_digest(key, mode).await?.as_ref() != Some(&item.digest) {
            return Ok(());
        }
        if !self.repo.prune {
            service.mark(key, None).await?;
            return self.agree(key, &item.path, Some(item.digest.clone()), None, &self.commit()).await;
        }
        let (commit, items) = (self.commit(), &service.items);
        let out = std::mem::take(&mut self.out);
        let mut pass = Pass { repo: self.repo, commit: &commit, items, rule: Rule::Git, out };
        let deleted = match split(key) {
            ("agent", id) => pass.delete(&items.agents, id).await,
            ("script", id) => pass.delete(&items.scripts, id).await,
            (_, id) => pass.delete(&items.workflows, id).await,
        };
        self.out = pass.out;
        deleted?;
        service.records.delete(key).await.map(drop)
    }

    /// Both sides have the same now.
    async fn agree(
        &self,
        key: &str,
        path: &str,
        digest: Option<String>,
        blob: Option<&String>,
        commit: &str,
    ) -> Result<()> {
        let record = ItemRecord {
            id: key.to_owned(),
            repo_id: self.repo.id.clone(),
            path: path.to_owned(),
            digest,
            blob: blob.cloned(),
            commit: Some(commit.to_owned()),
            synced_at: Some(Utc::now()),
            trouble: None,
        };
        self.service.records.put(&record).await
    }

    /// What needs no commit: records, and what waits for a person.
    async fn settle(&self, plans: &BTreeMap<String, Plan>, status: &mut RepoStatus) -> Result<()> {
        (status.conflicts, status.blocked) = (Vec::new(), Vec::new());
        for (key, plan) in plans {
            let (record, local) = (self.side.records.get(key), self.side.items.get(key));
            let path = record.map(|r| &r.path).filter(|p| !p.is_empty()).or(local.map(|l| &l.path));
            let path = path.or_else(|| self.remote.get(key).map(|remote| &remote.path)).cloned().unwrap_or_default();
            match plan {
                Plan::Keep => {
                    if let Some(record) = record {
                        // Synced from git only until now. First, as the
                        // record says that this was done.
                        if let (true, Some(blob)) = (self.two_way() && self.side.unrecorded.contains(key), &record.blob)
                        {
                            let source = self.repo.source(&record.path, &self.commit(), blob);
                            self.service.mark(key, Some(&source)).await?;
                        }
                        let moved = self.remote.get(key).map(|remote| remote.path.clone());
                        let kept = ItemRecord { trouble: None, path: moved.unwrap_or(path), ..record.clone() };
                        if kept != *record || self.side.unrecorded.contains(key) {
                            self.service.records.put(&kept).await?;
                        }
                    }
                    if !self.two_way() && self.side.sourced.contains(key) {
                        self.service.mark(key, None).await?;
                    }
                }
                Plan::Agree { path, blob } => {
                    let digest = local.map(|item| item.digest.clone());
                    self.agree(key, path, digest, Some(blob), &self.commit()).await?;
                    let source = self.two_way().then(|| self.repo.source(path, &self.commit(), blob));
                    self.service.mark(key, source.as_ref()).await?;
                }
                Plan::Forget => {
                    self.service.records.delete(key).await?;
                    if self.side.withdrawn.contains_key(key) {
                        self.service.mark(key, None).await?;
                    }
                }
                Plan::Trouble(kind, reason) => {
                    let digest = local.map(|item| item.digest.clone());
                    let trouble = Some(Trouble { kind: *kind, reason: reason.clone(), digest });
                    let fresh =
                        || ItemRecord { id: key.clone(), repo_id: self.repo.id.clone(), ..ItemRecord::default() };
                    let record = ItemRecord { trouble, path: path.clone(), ..record.cloned().unwrap_or_else(fresh) };
                    self.service.records.put(&record).await?;
                    let (kind_name, id) = split(key);
                    let problem = ItemProblem { kind: kind_name.into(), id: id.into(), path, reason: reason.clone() };
                    let list = match kind {
                        TroubleKind::Blocked => &mut status.blocked,
                        TroubleKind::Conflict => &mut status.conflicts,
                    };
                    list.push(problem);
                }
                Plan::Write { .. } | Plan::Remove { .. } | Plan::Import | Plan::Delete => {}
            }
        }
        Ok(())
    }

    /// `(item, path, new content)` for every file to change.
    fn changes(&self, plans: &BTreeMap<String, Plan>) -> Vec<(String, String, Option<String>)> {
        let change = |(key, plan): (&String, &Plan)| match plan {
            Plan::Write { path, blob } => Some((key.clone(), path.clone(), Some(blob.clone()))),
            Plan::Remove { path } => Some((key.clone(), path.clone(), None)),
            _ => None,
        };
        plans.iter().filter_map(change).collect()
    }

    /// Record what was pushed.
    async fn finish(&self, plans: &BTreeMap<String, Plan>, commit: Option<&str>) -> Result<()> {
        let Some(commit) = commit else { return Ok(()) };
        for (key, plan) in plans {
            match plan {
                Plan::Write { path, blob } => {
                    let digest = self.side.items.get(key).map(|item| item.digest.clone());
                    self.agree(key, path, digest, Some(blob), commit).await?;
                    let source = self.two_way().then(|| self.repo.source(path, commit, blob));
                    self.service.mark(key, source.as_ref()).await?;
                }
                Plan::Remove { .. } => {
                    self.service.records.delete(key).await?;
                    if self.side.withdrawn.contains_key(key) {
                        self.service.mark(key, None).await?;
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }
}

/// Everything about a repository that is going away or stops taking items.
pub(super) async fn forget(service: &DefinitionRepos, repo_id: &str) -> Result<()> {
    let of_repo = || [("repo_id".to_owned(), repo_id.into())].into_iter().collect();
    for record in service.records.find(of_repo()).await? {
        service.records.delete(record.id()).await?;
    }
    for change in service.changes.find(of_repo()).await? {
        service.changes.delete(change.id()).await?;
    }
    Ok(())
}

/// An answer for a key that names no item here.
pub(super) fn unknown(key: &str) -> Error {
    let (kind, id) = split(key);
    Error::NotFound(format!("{kind} '{id}' has nothing to resolve in this repository"))
}
