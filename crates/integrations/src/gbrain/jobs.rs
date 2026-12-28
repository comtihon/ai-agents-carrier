//! The part of gbrain's maintenance that concerns a whole gbrain server, not
//! one brain, and the brains each such job is enabled for.
//!
//! Several brains may be on one server: sources of the same gbrain, each with
//! a credential of its own. A server-wide phase does the same work whichever
//! of them asks, so it runs once, for a brain somebody enabled it for.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::Arc;

use carrier_core::model::WorkflowDefinition;
use carrier_core::ports::{KeyValueStore, LeaseStore, Repository, RunStore};
use carrier_core::step::Step;
use carrier_core::{json, Error, Result, Value};
use chrono::Utc;
use serde::{Deserialize, Serialize};

use super::brain::{Brain, GLOBAL};
use super::brains::{BrainRef, Brains};

/// Key-value namespace of the setting; [`super::NAMESPACE`] is swept.
const SETTINGS: &str = "gbrain_jobs";

/// Phases gbrain limits to the source it is called for. Taken from its code
/// (`source_id` reaches their queries), not from `needs_source` of
/// `list_maintenance_phases`, which is about something else.
const OF_ONE_SOURCE: [&str; 11] = [
    "extract",
    "extract_facts",
    "extract_atoms",
    "synthesize_concepts",
    "consolidate",
    "propose_takes",
    "calibration_profile",
    "orphans",
    "schema-suggest",
    "patterns",
    "enrich_thin",
];

/// A server-wide job: phases that are enabled together.
#[derive(Debug, Serialize)]
pub struct ServerJob {
    /// Its stable name.
    pub key: &'static str,
    /// For people.
    pub name: &'static str,
    /// What it does.
    pub description: &'static str,
    /// The phases of gbrain it stands for.
    pub phases: &'static [&'static str],
}

static SERVER_JOBS: [ServerJob; 7] = [
    ServerJob {
        key: "sync",
        name: "Sync",
        description: "Brings the server's one repository checkout up to date and imports what changed.",
        phases: &["sync"],
    },
    ServerJob {
        key: "ingest",
        name: "Ingest",
        description: "Writes the captures the server received as pages.",
        phases: &["ingest"],
    },
    ServerJob {
        key: "embed",
        name: "Embeddings",
        description: "Embeds every chunk of the server that has no embedding.",
        phases: &["embed"],
    },
    ServerJob {
        key: "facts",
        name: "Queued facts",
        description: "Absorbs the server's queue of facts work.",
        phases: &["facts_drain"],
    },
    ServerJob {
        key: "lint",
        name: "Lint and backlinks",
        description: "Checks and repairs the pages of the server's checkout.",
        phases: &["lint", "backlinks"],
    },
    ServerJob {
        key: "synthesize",
        name: "Dream: synthesize",
        description: "Agents write pages from the server's transcripts, into the brain the job runs for.",
        phases: &["synthesize"],
    },
    ServerJob {
        key: "drift",
        name: "Dream: drift",
        description: "Agents check takes of all sources of the server against newer evidence.",
        phases: &["drift"],
    },
];

/// Also every phase nobody classified: running a new one once too few is
/// repaired at its next time, spending on it twice is not.
static MAINTENANCE: ServerJob = ServerJob {
    key: "maintenance",
    name: "Maintenance of all sources",
    description: "The other phases that go over every source of the server: repairs, takes, people, questions, \
                  clean-up.",
    phases: &[
        "fence_repair",
        "content_repair",
        "unindexed_files",
        "resolve_symbol_edges",
        "recompute_emotional_weight",
        "grade_takes",
        "edge_contradictions",
        "claim_conflicts",
        "synthesize_people",
        "standing_questions",
        "ideas",
        "chronicle",
        "conversation_facts_backfill",
        "skillopt",
        "learning_derive",
        "purge",
        "bookkeeping_gc",
    ],
};

fn all_jobs() -> impl Iterator<Item = &'static ServerJob> {
    SERVER_JOBS.iter().chain([&MAINTENANCE])
}

/// The job `phase` belongs to; `None` when gbrain limits it to one source.
pub(super) fn server_job(phase: &str) -> Option<&'static ServerJob> {
    if OF_ONE_SOURCE.contains(&phase) {
        return None;
    }
    Some(SERVER_JOBS.iter().find(|job| job.phases.contains(&phase)).unwrap_or(&MAINTENANCE))
}

/// The phase a step runs or plans, as it is written there.
fn phase_of(step: &Step) -> Option<&str> {
    match step.kind.as_str() {
        "gbrain_maintenance" => step.config.get("phase")?.as_str(),
        "gbrain_call" => step.config.get("arguments")?.get("phase")?.as_str(),
        _ => None,
    }
}

/// The first server-wide phase of a workflow.
pub(super) fn first_server_phase(workflow: &WorkflowDefinition) -> Option<&str> {
    workflow.steps.iter().filter_map(phase_of).find(|phase| server_job(phase).is_some())
}

/// Where a phase runs.
pub(super) enum Place {
    At(Arc<Brain>),
    /// No brain may run it, and why.
    Nowhere(String),
}

/// What [`ServerJobs`] is built from.
pub struct ServerJobsDeps {
    /// All brains.
    pub brains: Arc<Brains>,
    /// Keeps the setting and which times were served.
    pub values: Arc<dyn KeyValueStore>,
    /// Keeps a phase from running twice at a time.
    pub leases: Arc<dyn LeaseStore>,
    /// Tells whether a run that holds a phase still exists.
    pub runs: Arc<dyn RunStore>,
    /// What was switched on before the setting existed.
    pub workflows: Arc<dyn Repository<WorkflowDefinition>>,
}

/// Decides whether, where and when server-wide phases run.
pub struct ServerJobs {
    pub(super) deps: ServerJobsDeps,
}

/// Body of `PUT /integrations/gbrain/server-jobs/{job}`.
#[derive(Debug, Clone, Deserialize)]
pub struct ServerJobRequest {
    /// Ids of all brains the job is enabled for.
    pub brains: Vec<String>,
}

/// The settings page of the server-wide jobs.
#[derive(Debug, Serialize)]
pub struct ServerJobsView {
    jobs: Vec<JobView>,
    servers: Vec<ServerView>,
}

#[derive(Debug, Serialize)]
struct JobView {
    #[serde(flatten)]
    job: &'static ServerJob,
    /// The configured brains it is enabled for.
    brains: Vec<String>,
}

#[derive(Debug, Serialize)]
struct ServerView {
    /// Host, port and path by which brains are taken to be on one server.
    server: String,
    brains: Vec<BrainName>,
}

#[derive(Debug, Serialize)]
struct BrainName {
    id: String,
    name: String,
}

fn setting(brain: &str, job: &ServerJob) -> String {
    format!("{brain}:{}", job.key)
}

impl ServerJobs {
    /// Without any I/O.
    pub fn new(deps: ServerJobsDeps) -> Self {
        Self { deps }
    }

    /// All brains.
    pub fn brains(&self) -> &Arc<Brains> {
        &self.deps.brains
    }

    /// Decide for brains seen for the first time which jobs they run: those
    /// they have a switched-on workflow for, so that an upgrade stops nothing,
    /// and all when they have a server for themselves. Otherwise somebody has
    /// to choose: it decides whose credential pays and where pages go.
    ///
    /// This is decided for good, so not while a brain cannot be used: it may
    /// be on any server.
    pub async fn settle(&self) -> Result<()> {
        let brains = self.deps.brains.configured().await?;
        let known: HashSet<String> = self.deps.values.keys(SETTINGS).await?.into_iter().collect();
        let is_new = |brain: &Brain| all_jobs().any(|job| !known.contains(&setting(brain.id(), job)));
        if !brains.iter().any(|(brain, _)| is_new(brain)) {
            return Ok(());
        }
        if let Some((brain, _)) = brains.iter().find(|(_, server)| server.is_none()) {
            tracing::warn!(
                brain = brain.id(),
                "the settings of a gbrain brain cannot be used now: which server-wide jobs new brains run is decided \
                 once they can"
            );
            return Ok(());
        }
        let used = self.used(&brains).await?;
        for (brain, server) in brains.iter().filter(|(brain, _)| is_new(brain)) {
            let alone = brains.iter().filter(|(_, other)| other == server).count() == 1;
            let (mut on, mut off) = (false, Vec::new());
            for job in all_jobs() {
                let key = setting(brain.id(), job);
                let enabled = alone || used.contains(&key);
                let value = json!({ "enabled": enabled, "by": null, "at": Utc::now() });
                let decided = self.deps.values.set_once(SETTINGS, &key, value, None).await?;
                on |= enabled;
                off.extend((decided && !enabled).then_some(job.key));
            }
            if !on && !off.is_empty() {
                tracing::warn!(
                    brain = brain.id(),
                    jobs = off.join(", "),
                    "a gbrain brain shares its server with others, so no server-wide job is enabled for it; choose the \
                     brains of each job with PUT /integrations/gbrain/server-jobs/{{job}}"
                );
            }
        }
        Ok(())
    }

    /// Settings under which the switched-on workflows would go on as they are.
    /// Goes by `brains` alone: asking again might find one of them unusable.
    async fn used(&self, brains: &[(Arc<Brain>, Option<String>)]) -> Result<HashSet<String>> {
        let known = |id: &str| brains.iter().map(|(brain, _)| brain.id()).find(|brain| *brain == id);
        let mut used = HashSet::new();
        for workflow in self.deps.workflows.list().await?.iter().filter(|w| w.enabled) {
            for (step, phase) in workflow.steps.iter().filter_map(|step| Some((step, phase_of(step)?))) {
                let named = BrainRef::from(step.config.get("brain").and_then(Value::as_str).unwrap_or_default());
                let team = workflow.ownership.team_id.as_deref();
                let brain = match &named {
                    BrainRef::Team => team.and_then(known).or_else(|| known(GLOBAL)),
                    BrainRef::Global => known(GLOBAL),
                    BrainRef::Of(id) if team == Some(id) => known(id),
                    BrainRef::Of(_) | BrainRef::Server => None,
                };
                let Some(brain) = brain else { continue };
                // A phase that is only known at run time may be any.
                let jobs = all_jobs().filter(|job| match server_job(phase) {
                    _ if phase.contains('{') => true,
                    Some(of_phase) => of_phase.key == job.key,
                    None => false,
                });
                used.extend(jobs.map(|job| setting(brain, job)));
            }
        }
        Ok(used)
    }

    async fn is_enabled(&self, brain: &str, job: &ServerJob) -> Result<bool> {
        let key = setting(brain, job);
        let mut stored = self.deps.values.get(SETTINGS, &key).await?;
        if stored.is_none() {
            self.settle().await?;
            stored = self.deps.values.get(SETTINGS, &key).await?;
        }
        Ok(stored.is_some_and(|stored| stored["enabled"] == true))
    }

    /// The brain by which a step of a workflow of `team` runs `phase`.
    pub(super) async fn place(&self, team: Option<&str>, named: &BrainRef, phase: &str) -> Result<Place> {
        let brains = &self.deps.brains;
        let Some(job) = server_job(phase) else { return Ok(Place::At(brains.for_step(team, named).await?)) };
        let brain = match named {
            BrainRef::Server => match self.enabled_beside(team, job).await?.into_iter().next() {
                Some(brain) => brain,
                None => {
                    return Ok(Place::Nowhere(format!(
                        "the server-wide job '{0}' is enabled for no brain of this gbrain server; choose one with \
                         PUT /integrations/gbrain/server-jobs/{0}",
                        job.key
                    )))
                }
            },
            // Whoever planned an item submits it, too.
            BrainRef::Of(id) if team != Some(id) => {
                match self.enabled_beside(team, job).await?.into_iter().find(|brain| brain.id() == id) {
                    Some(brain) => brain,
                    None => brains.for_step(team, named).await?,
                }
            }
            _ => brains.for_step(team, named).await?,
        };
        if self.is_enabled(brain.id(), job).await? {
            return Ok(Place::At(brain));
        }
        Ok(Place::Nowhere(format!(
            "the server-wide job '{0}' is not enabled for brain '{1}'; see PUT /integrations/gbrain/server-jobs/{0}",
            job.key,
            brain.id()
        )))
    }

    /// The brains `job` is enabled for on the server of `team`'s brain, that
    /// one first.
    async fn enabled_beside(&self, team: Option<&str>, job: &ServerJob) -> Result<Vec<Arc<Brain>>> {
        let own = self.deps.brains.for_step(team, &BrainRef::Team).await?;
        let server = own.server().await;
        let mut found = Vec::new();
        for (brain, on) in self.deps.brains.usable().await? {
            if Some(on) == server && self.is_enabled(brain.id(), job).await? {
                found.push(brain);
            }
        }
        found.sort_by_key(|brain| brain.id() != own.id());
        Ok(found)
    }

    /// The jobs, the brains they are enabled for, and which brains share a
    /// server. A brain that cannot be used now is on no server, but its jobs
    /// are shown: who saves the list again must not switch them off unknowingly.
    pub async fn describe(&self) -> Result<ServerJobsView> {
        self.settle().await?;
        let brains = self.deps.brains.configured().await?;
        let mut jobs = Vec::new();
        for job in all_jobs() {
            let mut enabled = Vec::new();
            for (brain, _) in &brains {
                let stored = self.deps.values.get(SETTINGS, &setting(brain.id(), job)).await?;
                if stored.is_some_and(|stored| stored["enabled"] == true) {
                    enabled.push(brain.id().to_owned());
                }
            }
            jobs.push(JobView { job, brains: enabled });
        }
        let mut servers: BTreeMap<String, Vec<BrainName>> = BTreeMap::new();
        for (brain, server) in brains.into_iter().filter_map(|(brain, server)| Some((brain, server?))) {
            servers.entry(server).or_default().push(BrainName { id: brain.id().to_owned(), name: brain.name() });
        }
        let servers = servers.into_iter().map(|(server, brains)| ServerView { server, brains }).collect();
        Ok(ServerJobsView { jobs, servers })
    }

    /// Enable `job` for exactly these of the configured brains, and for none
    /// that is unusable now or was removed: it may come back.
    pub async fn enable(&self, job: &str, request: &ServerJobRequest, actor: Option<&str>) -> Result<()> {
        let unknown = || Error::NotFound(format!("gbrain has no server-wide job '{job}'"));
        let job = all_jobs().find(|known| known.key == job).ok_or_else(unknown)?;
        let brains = self.deps.brains.configured().await?;
        let is_known = |id: &&String| brains.iter().any(|(brain, _)| brain.id() == id.as_str());
        let unknown: Vec<&str> = request.brains.iter().filter(|id| !is_known(id)).map(String::as_str).collect();
        if !unknown.is_empty() {
            let known: Vec<&str> = brains.iter().map(|(brain, _)| brain.id()).collect();
            let (unknown, known) = (unknown.join(", "), known.join(", "));
            return Err(Error::BadRequest(format!("unknown brains: {unknown} (configured: {known})")));
        }
        let stored = self.deps.values.keys(SETTINGS).await?;
        let mut settings: BTreeSet<String> = brains.iter().map(|(brain, _)| setting(brain.id(), job)).collect();
        settings.extend(stored.into_iter().filter(|key| key.ends_with(&setting("", job))));
        let chosen: Vec<String> = request.brains.iter().map(|id| setting(id, job)).collect();
        for key in settings {
            let value = json!({ "enabled": chosen.contains(&key), "by": actor, "at": Utc::now() });
            self.deps.values.set(SETTINGS, &key, value, None).await?;
        }
        Ok(())
    }
}
