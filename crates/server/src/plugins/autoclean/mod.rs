//! Autoclean: deletes scripts, agents and runs nobody needs any more, by the
//! rules of an administrator. Off until one sets a rule.
//!
//! Scripts and agents stay in a trash for [`TRASH_DAYS`]; runs are gone at
//! once. What a rule finds is protected again right before it is deleted
//! ([`runs`], [`items`]), since minutes may have passed.
//!
//! Everything that protects something is read without leaving anything out: a
//! workflow, pin or approval that cannot be read ends the pass before it
//! deletes anything.

mod items;
mod raw;
mod records;
mod routes;
mod runs;
mod settings;
mod usage;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, OnceLock, Weak};
use std::time::Duration;

use async_trait::async_trait;
use carrier_auth::access::Scoped;
use carrier_auth::settings::{AdminSettings, SectionEntry, SettingsSection};
use carrier_auth::visibility::require_super_admin;
use carrier_core::model::{AgentDefinition, Caller, Document, WorkflowDefinition};
use carrier_core::ports::{LeaseStore, MaintenanceJob, Repository, RunStore};
use carrier_core::{json, Error, Object, Result, Value};
use carrier_steps::scripts::ScriptDefinition;
use carrier_store::Store;
use carrier_workflow::RunService;
use chrono::{DateTime, TimeDelta, Utc};
use uuid::Uuid;

use self::items::{Found, Item, Items};
use self::records::{Cleaned, Kind, LogEntry, Pin, Trashed};
use self::runs::{by_workflow, FoundRun};
use crate::app::{AgentTargets, Base, Extensions, Plugin, Services};

pub use self::records::Kind as CleanedKind;
pub use self::settings::AutocleanSettings;
pub use self::usage::LastUse;

/// How long a cleaned script or agent can be restored.
pub const TRASH_DAYS: i64 = 30;
/// How long the log reaches back.
const LOG_DAYS: i64 = 365;
/// Runs deleted in one pass; the next one goes on.
const MAX_RUNS: usize = 5000;
/// Items a preview names.
const MAX_SHOWN: usize = 200;
const MAX_ERRORS: usize = 20;
const LEASE: &str = "autoclean";
const LEASE_TTL: Duration = Duration::from_secs(2 * 60);

/// See the module.
pub(crate) struct Autoclean {
    store: Store,
    settings: AdminSettings,
    usage: Arc<dyn LastUse>,
    scripts: Arc<dyn Repository<ScriptDefinition>>,
    agents: Arc<dyn Repository<AgentDefinition>>,
    workflows: Arc<dyn Repository<WorkflowDefinition>>,
    scoped_scripts: Scoped<ScriptDefinition>,
    scoped_agents: Scoped<AgentDefinition>,
    run_store: Arc<dyn RunStore>,
    pins: Arc<dyn Repository<Pin>>,
    trash: Arc<dyn Repository<Trashed>>,
    log: Arc<dyn Repository<LogEntry>>,
    leases: Arc<dyn LeaseStore>,
    late: OnceLock<Late>,
    clock: Clock,
}

/// The time; tests have another one.
pub type Clock = fn() -> DateTime<Utc>;

/// What exists once the process is built. Weak: the run service owns the jobs.
struct Late {
    runs: Weak<RunService>,
    targets: Arc<dyn AgentTargets>,
}

/// What the rules find now.
struct Plan {
    scripts: Items<ScriptDefinition>,
    agents: Items<AgentDefinition>,
    runs: Vec<FoundRun>,
}

fn who(caller: &Caller) -> Option<String> {
    let subject = caller.subject()?;
    subject.name.clone().or_else(|| subject.email.clone()).or_else(|| Some(subject.id.clone()))
}

fn allowed(caller: &Caller) -> Result<()> {
    require_super_admin(caller, "manage autoclean")
}

fn part<T: serde::Serialize>(items: &Items<T>) -> Value {
    let shown = &items.found[..items.found.len().min(MAX_SHOWN)];
    json!({ "count": items.found.len(), "items": shown, "unknown": items.unknown })
}

impl Autoclean {
    fn new(base: &Base, usage: Arc<dyn LastUse>, clock: Clock) -> Self {
        let store = &base.store;
        let scripts: Arc<dyn Repository<ScriptDefinition>> = store.repository();
        Self {
            settings: base.admin_settings.clone(),
            usage,
            scoped_scripts: Scoped::new(Arc::clone(&scripts), Arc::clone(&base.catalog)),
            scoped_agents: Scoped::new(Arc::clone(&base.agents), Arc::clone(&base.catalog)),
            scripts,
            agents: Arc::clone(&base.agents),
            workflows: Arc::clone(&base.workflows),
            run_store: store.runs(),
            pins: store.repository(),
            trash: store.repository(),
            log: store.repository(),
            leases: store.leases(),
            store: store.clone(),
            late: OnceLock::new(),
            clock,
        }
    }

    async fn pinned(&self, kind: Kind) -> Result<BTreeSet<String>> {
        let pins = self.pins.list_all().await?;
        Ok(pins.into_iter().filter(|pin| pin.kind == kind).map(|pin| pin.item_id).collect())
    }

    async fn plan(&self, settings: &AutocleanSettings, now: DateTime<Utc>) -> Result<Plan> {
        let unfinished = self.unfinished().await?;
        let references = self.references(&unfinished).await?;
        Ok(Plan {
            scripts: self.items(&self.scripts, &settings.scripts, &references, now).await?,
            agents: self.items(&self.agents, &settings.agents, &references, now).await?,
            runs: self.runs(&settings.runs, &unfinished, now).await?,
        })
    }

    /// What `settings` would delete now. Deletes nothing.
    pub async fn preview(&self, caller: &Caller, settings: &AutocleanSettings) -> Result<Value> {
        allowed(caller)?;
        settings.check()?;
        let plan = self.plan(settings, (self.clock)()).await?;
        let names: BTreeMap<String, String> =
            self.workflows.list().await?.into_iter().map(|w| (w.id, w.name)).collect();
        Ok(json!({
            "scripts": part(&plan.scripts),
            "agents": part(&plan.agents),
            "runs": { "count": plan.runs.len(), "workflows": by_workflow(&plan.runs, &names) },
        }))
    }

    pub async fn overview(&self, caller: &Caller) -> Result<Value> {
        allowed(caller)?;
        Ok(json!({
            "last_run": self.log(caller, 1).await?.pop(),
            "usage_known": self.usage.recorded_since().await?.is_some(),
            "trash": self.trash.list().await?.len(),
            "trash_days": TRASH_DAYS,
        }))
    }

    /// Newest first.
    pub async fn log(&self, caller: &Caller, limit: usize) -> Result<Vec<LogEntry>> {
        allowed(caller)?;
        let mut entries = self.log.list().await?;
        entries.sort_by_key(|entry| std::cmp::Reverse(entry.at));
        entries.truncate(limit);
        Ok(entries)
    }

    pub async fn trashed(&self, caller: &Caller) -> Result<Vec<Trashed>> {
        allowed(caller)?;
        let mut trashed = self.trash.list().await?;
        trashed.sort_by_key(|entry| std::cmp::Reverse(entry.deleted_at));
        Ok(trashed)
    }

    pub async fn pins(&self, caller: &Caller) -> Result<Vec<Pin>> {
        allowed(caller)?;
        self.pins.list().await
    }

    /// Never clean this one.
    pub async fn pin(&self, caller: &Caller, kind: Kind, id: &str) -> Result<()> {
        allowed(caller)?;
        let exists = match kind {
            Kind::Script => self.scripts.get(id).await?.is_some(),
            Kind::Agent => self.agents.get(id).await?.is_some(),
            Kind::Run => self.run_store.get(id).await?.is_some(),
        };
        if !exists {
            return Err(Error::NotFound(format!("{} '{id}' not found", kind.label())));
        }
        self.put_pin(caller, kind, id).await
    }

    async fn put_pin(&self, caller: &Caller, kind: Kind, id: &str) -> Result<()> {
        let pin = Pin { id: kind.key(id), kind, item_id: id.to_owned(), by: who(caller), at: Utc::now() };
        self.pins.put(&pin).await
    }

    pub async fn unpin(&self, caller: &Caller, kind: Kind, id: &str) -> Result<()> {
        allowed(caller)?;
        self.pins.delete(&kind.key(id)).await.map(drop)
    }

    /// Bring a script or an agent back as it was. It is pinned: the rule that
    /// cleaned it would do so again.
    pub async fn restore(&self, caller: &Caller, id: &str) -> Result<Trashed> {
        allowed(caller)?;
        let entry = self.trash.get(id).await?;
        let entry = entry.ok_or_else(|| Error::NotFound("this is not in the trash any more".into()))?;
        // First, so that no pass comes in between.
        let had_pin = self.pins.get(&entry.kind.key(&entry.item_id)).await?.is_some();
        self.put_pin(caller, entry.kind, &entry.item_id).await?;
        let restored = match entry.kind {
            Kind::Script => put_back(&self.scripts, &entry).await,
            Kind::Agent => put_back(&self.agents, &entry).await,
            Kind::Run => Err(Error::Conflict("runs are deleted for good".into())),
        };
        if let Err(error) = restored {
            if !had_pin {
                self.pins.delete(&entry.kind.key(&entry.item_id)).await?;
            }
            return Err(error);
        }
        self.trash.delete(id).await?;
        tracing::info!(kind = entry.kind.label(), item = entry.item_id, by = who(caller), "restored from the trash");
        Ok(entry)
    }

    /// One pass. `None`: another one is going on.
    async fn sweep(&self) -> Result<Option<LogEntry>> {
        let holder = Uuid::new_v4().to_string();
        if !self.leases.acquire(LEASE, &holder, 1, LEASE_TTL, Utc::now()).await? {
            self.leases.release(LEASE, &holder).await?;
            return Ok(None);
        }
        let done = self.sweep_locked(&holder, (self.clock)()).await;
        self.leases.release(LEASE, &holder).await?;
        done.map(Some)
    }

    async fn sweep_locked(&self, holder: &str, now: DateTime<Utc>) -> Result<LogEntry> {
        self.forget_old(now).await?;
        let settings: AutocleanSettings = self.settings.get().await?;
        settings.check()?;
        let mut entry = LogEntry {
            id: Uuid::new_v4().to_string(),
            at: now,
            scripts: 0,
            agents: 0,
            runs: 0,
            runs_by_workflow: BTreeMap::new(),
            items: Vec::new(),
            errors: Vec::new(),
            settings: json!(settings),
        };
        let plan = self.plan(&settings, now).await?;
        for found in &plan.scripts.found {
            let done = self.clean(&self.scripts, &self.scoped_scripts, found).await;
            entry.scripts += u32::from(noted(&mut entry, Kind::Script, found, done));
        }
        for found in &plan.agents.found {
            let done = self.clean(&self.agents, &self.scoped_agents, found).await;
            if noted(&mut entry, Kind::Agent, found, done) {
                entry.agents += 1;
                if let Some(late) = self.late.get() {
                    if let Err(error) = late.targets.agent_deleted(&found.id).await {
                        failed(&mut entry, Kind::Agent, &found.id, &error);
                    }
                }
            }
        }
        for (done, run) in plan.runs.iter().take(MAX_RUNS).enumerate() {
            if done % 50 == 0 && !self.leases.renew(LEASE, holder, LEASE_TTL).await? {
                entry.errors.push("interrupted: another pass took over".into());
                break;
            }
            match self.clean_run(run).await {
                Ok(true) => {
                    entry.runs += 1;
                    *entry.runs_by_workflow.entry(run.workflow_id.clone()).or_default() += 1;
                }
                Ok(false) => {}
                Err(error) => failed(&mut entry, Kind::Run, &run.id, &error),
            }
        }
        if entry.scripts + entry.agents + entry.runs > 0 || !entry.errors.is_empty() {
            self.log.put(&entry).await?;
        }
        Ok(entry)
    }

    async fn clean_run(&self, run: &FoundRun) -> Result<bool> {
        let service = self.late.get().and_then(|late| late.runs.upgrade());
        let service = service.ok_or_else(|| Error::Unavailable("the run service is not running".into()))?;
        Ok(self.is_still_free(run).await? && service.discard(&run.id).await?)
    }

    /// Into the trash. False when it was changed, pinned or deleted meanwhile.
    async fn clean<T: Item>(
        &self,
        stored: &Arc<dyn Repository<T>>,
        scoped: &Scoped<T>,
        found: &Found<T>,
    ) -> Result<bool> {
        let unchanged = stored.get(&found.id).await?.is_some_and(|now| now == found.item);
        if !unchanged || self.pins.get(&T::SORT.key(&found.id)).await?.is_some() {
            return Ok(false);
        }
        let now = (self.clock)();
        let entry = Trashed {
            id: Uuid::new_v4().to_string(),
            kind: T::SORT,
            item_id: found.id.clone(),
            name: found.name.clone(),
            reason: found.reason.clone(),
            item: serde_json::to_string(&found.item).map_err(Error::internal)?,
            deleted_at: now,
            expires_at: now + TimeDelta::days(TRASH_DAYS),
        };
        // First, so that nothing is lost when carrier stops in between.
        self.trash.put(&entry).await?;
        if let Err(error) = scoped.delete(&Caller::System, &found.id).await {
            self.trash.delete(&entry.id).await?;
            return match error {
                Error::NotFound(_) => Ok(false),
                error => Err(error),
            };
        }
        tracing::info!(kind = T::SORT.label(), item = found.id, reason = found.reason, "cleaned into the trash");
        Ok(true)
    }

    async fn forget_old(&self, now: DateTime<Utc>) -> Result<()> {
        for entry in self.trash.list().await?.iter().filter(|entry| entry.expires_at < now) {
            self.trash.delete(entry.id()).await?;
        }
        let oldest = now - TimeDelta::days(LOG_DAYS);
        for entry in self.log.list().await?.iter().filter(|entry| entry.at < oldest) {
            self.log.delete(entry.id()).await?;
        }
        Ok(())
    }
}

async fn put_back<T: Document>(stored: &Arc<dyn Repository<T>>, entry: &Trashed) -> Result<()> {
    let item: T = serde_json::from_str(&entry.item)
        .map_err(|error| Error::Internal(format!("the trashed {} cannot be read: {error}", entry.kind.label())))?;
    stored.insert(&item).await.map_err(|error| match error {
        Error::Conflict(_) => {
            Error::Conflict(format!("there is a new {} '{}' by now", entry.kind.label(), entry.item_id))
        }
        other => other,
    })
}

fn failed(entry: &mut LogEntry, kind: Kind, id: &str, error: &Error) {
    tracing::warn!(kind = kind.label(), id, %error, "not cleaned");
    if entry.errors.len() < MAX_ERRORS {
        entry.errors.push(format!("{} '{id}': {error}", kind.label()));
    }
}

/// Whether it is gone.
fn noted<T>(entry: &mut LogEntry, kind: Kind, found: &Found<T>, done: Result<bool>) -> bool {
    match done {
        Ok(true) => {
            let (id, name, reason) = (found.id.clone(), found.name.clone(), found.reason.clone());
            entry.items.push(Cleaned { kind, id, name, reason });
            true
        }
        Ok(false) => false,
        Err(error) => {
            failed(entry, kind, &found.id, &error);
            false
        }
    }
}

/// `autoclean.sweep`.
struct SweepJob(Arc<Autoclean>);

#[async_trait]
impl MaintenanceJob for SweepJob {
    fn name(&self) -> &'static str {
        "autoclean.sweep"
    }

    fn description(&self) -> &'static str {
        "Deletes the scripts, agents and runs the autoclean rules of the administrators find, and empties the trash."
    }

    async fn run(&self, _: Object) -> Result<Value> {
        Ok(match self.0.sweep().await? {
            Some(LogEntry { scripts, agents, runs, errors, .. }) => {
                json!({ "scripts": scripts, "agents": agents, "runs": runs, "errors": errors })
            }
            None => json!({ "skipped": "another pass is going on" }),
        })
    }
}

/// See the module.
pub struct AutocleanPlugin {
    /// Instead of the usage statistics.
    usage: Option<Arc<dyn LastUse>>,
    clock: Clock,
    built: OnceLock<Arc<Autoclean>>,
}

impl Default for AutocleanPlugin {
    fn default() -> Self {
        Self { usage: None, clock: Utc::now, built: OnceLock::new() }
    }
}

impl AutocleanPlugin {
    /// Goes by what `usage` says instead of by the usage statistics.
    pub fn new(usage: Arc<dyn LastUse>) -> Self {
        Self { usage: Some(usage), ..Self::default() }
    }

    #[must_use]
    pub fn with_clock(self, clock: Clock) -> Self {
        Self { clock, ..self }
    }
}

#[async_trait]
impl Plugin for AutocleanPlugin {
    async fn extend(&self, base: &Base) -> Result<Extensions> {
        let usage = self.usage.clone().unwrap_or_else(|| Arc::clone(&base.usage) as _);
        let autoclean = Arc::new(Autoclean::new(base, usage, self.clock));
        let _ = self.built.set(Arc::clone(&autoclean));
        let routes = routes::all(&autoclean, &base.settings.app.api_prefix);
        Ok(Extensions {
            routes,
            jobs: vec![Arc::new(SweepJob(autoclean))],
            sections: vec![SectionEntry::of::<AutocleanSettings>()],
            ..Extensions::default()
        })
    }

    fn connect(&self, services: &Services) -> Result<()> {
        if let Some(autoclean) = self.built.get() {
            let late = Late { runs: Arc::downgrade(&services.runs), targets: Arc::clone(&services.targets) };
            let _ = autoclean.late.set(late);
        }
        Ok(())
    }
}
