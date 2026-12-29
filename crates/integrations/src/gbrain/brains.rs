//! All brains of a deployment, and which one a workflow uses.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use carrier_auth::directory::Team;
use carrier_core::ports::Repository;
use carrier_core::{Error, Result};
use carrier_net::egress::EgressPolicy;
use carrier_net::TokenCache;
use serde::Serialize;

use super::brain::{Brain, TeamOf, GLOBAL};
use super::client::Tokens;
use super::settings::{BrainDeployment, DEFAULT_NAMESPACE};
use crate::shared::http::{Health, Status};
use crate::shared::secrets::Vault;
use crate::shared::settings::{Clients, IntegrationDoc, Source};

/// A token is replaced this long before it expires.
const TOKEN_SKEW: Duration = Duration::from_secs(30);

/// Operations of the contract by which carrier runs gbrain's maintenance.
const EXECUTOR_OPERATIONS: [&str; 5] =
    ["list_maintenance_phases", "run_maintenance", "plan_maintenance", "submit_maintenance_result", "list_events"];
/// Operations that only look things up.
const READ_OPERATIONS: [&str; 14] = [
    "get_brain_health",
    "search",
    "query",
    "get_page",
    "list_pages",
    "recall",
    "get_backlinks",
    "get_links",
    "get_tags",
    "get_timeline",
    "find_orphans",
    "sources_list",
    "sources_status",
    "whoami",
];

/// The deployment's part of the configuration.
#[derive(Default)]
pub struct BrainsConfig {
    /// `GBRAIN_*`; `None` without a URL.
    pub global: Option<BrainDeployment>,
    /// `GBRAIN_TEAMS`, by team id or exact name.
    pub teams: BTreeMap<String, BrainDeployment>,
    /// `GBRAIN_MAINTENANCE_TIMEOUT_SECONDS`: time limit of a call by a step;
    /// zero = 90 s.
    pub maintenance_timeout: Duration,
    /// `GBRAIN_CALL_OPERATIONS`; empty = what the executor needs and reading.
    pub call_operations: Vec<String>,
    /// `GBRAIN_WRITE_PREFIXES_ALLOWED`, in `a/b/` form.
    pub write_prefixes_allowed: Vec<String>,
    /// Whether grants for agents can be signed; only shown.
    pub grant_signing_key_set: bool,
}

/// What [`Brains`] is built from.
pub struct BrainDeps {
    /// The `integrations` collection; `None`: settings cannot be changed.
    pub settings: Option<Arc<dyn Repository<IntegrationDoc>>>,
    /// Names of teams, by which `GBRAIN_TEAMS` may refer to them.
    pub teams: Arc<dyn Repository<Team>>,
    /// Protects typed-in secrets.
    pub vault: Vault,
    /// HTTP clients.
    pub clients: Clients,
    /// What [`Clients::guarded`] may reach.
    pub egress: EgressPolicy,
}

/// What all brains have in common.
pub(super) struct Shared {
    pub config: BrainsConfig,
    pub settings: Option<Arc<dyn Repository<IntegrationDoc>>>,
    pub vault: Vault,
    pub clients: Clients,
    pub egress: EgressPolicy,
    pub tokens: Tokens,
}

/// Which brain a step names in `brain`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BrainRef {
    /// The team's if it has one, else the global one.
    Team,
    /// The global one.
    Global,
    /// This team's, which must be the workflow's own.
    Of(String),
    /// One on the same server that the server-wide job is enabled for.
    Server,
}

impl From<&str> for BrainRef {
    fn from(text: &str) -> Self {
        match text.trim() {
            "" | "team" => Self::Team,
            GLOBAL => Self::Global,
            "server" => Self::Server,
            id => Self::Of(id.to_owned()),
        }
    }
}

/// A configured brain in a list.
#[derive(Debug, Clone, Serialize)]
pub struct BrainInfo {
    /// `global` or the team's id.
    pub id: String,
    /// `global` or `team`.
    pub scope: &'static str,
    /// The team.
    pub team_id: Option<String>,
    /// Its name.
    pub team_name: Option<String>,
    /// For people.
    pub name: String,
    /// Where its settings come from.
    pub source: Source,
    /// Result of the connection test.
    #[serde(flatten)]
    pub status: Status,
    /// Slug namespace agents write under.
    pub write_namespace: String,
}

/// The global brain and those of teams.
pub struct Brains {
    shared: Arc<Shared>,
    teams: Arc<dyn Repository<Team>>,
    global: Arc<Brain>,
    of_teams: Mutex<HashMap<String, Arc<Brain>>>,
}

impl Brains {
    /// Nothing is contacted yet. Entries of `GBRAIN_TEAMS` that cannot be used
    /// are logged and left out; a bad global configuration is an error.
    pub fn new(mut config: BrainsConfig, deps: BrainDeps) -> Result<Self> {
        let global = config.global.take().filter(|d| !d.url.trim().is_empty());
        let global = global.map(BrainDeployment::checked).transpose()?;
        let teams =
            std::mem::take(&mut config.teams).into_iter().filter_map(|(team, entry)| match entry.checked_team() {
                Ok(entry) => Some((team, entry)),
                Err(error) => {
                    tracing::warn!(team, %error, "the GBRAIN_TEAMS entry is ignored");
                    None
                }
            });
        config.teams = teams.collect();
        if config.maintenance_timeout.is_zero() {
            config.maintenance_timeout = Duration::from_secs(90);
        }
        let shared = Arc::new(Shared {
            config,
            settings: deps.settings,
            vault: deps.vault,
            clients: deps.clients,
            egress: deps.egress,
            tokens: Arc::new(TokenCache::new(TOKEN_SKEW)),
        });
        let global = Arc::new(Brain::new(None, global, Arc::clone(&shared)));
        Ok(Self { shared, teams: deps.teams, global, of_teams: Mutex::default() })
    }

    /// The brain of no team.
    pub fn global(&self) -> &Arc<Brain> {
        &self.global
    }

    /// The brain of `team`, configured or not.
    pub async fn team(&self, team: &str) -> Arc<Brain> {
        let name = self.teams.get(team).await.unwrap_or_else(|error| {
            tracing::warn!(team, %error, "reading a team failed");
            None
        });
        self.of_team(TeamOf { id: team.to_owned(), name: name.map(|t| t.name) })
    }

    fn of_team(&self, team: TeamOf) -> Arc<Brain> {
        let mut known = self.of_teams.lock().unwrap_or_else(PoisonError::into_inner);
        // A new name may match another entry of GBRAIN_TEAMS.
        if let Some(brain) = known.get(&team.id).filter(|b| b.team.as_ref() == Some(&team)) {
            return Arc::clone(brain);
        }
        let entries = &self.shared.config.teams;
        let entry = entries.get(&team.id).or_else(|| entries.get(team.name.as_ref()?)).cloned();
        let configured = entry.is_some();
        let brain = Arc::new(Brain::new(Some(team.clone()), entry, Arc::clone(&self.shared)));
        // A wake names its brain before it proves anything: ids nobody knows
        // must not pile up.
        if team.name.is_some() || configured {
            known.insert(team.id, Arc::clone(&brain));
        }
        brain
    }

    /// The brain workflows of `team` use: its own if usable, else the global.
    pub async fn resolve(&self, team: Option<&str>) -> Arc<Brain> {
        if let Some(team) = team.filter(|t| !t.is_empty()) {
            let brain = self.team(team).await;
            if brain.usable().await.is_some() {
                return brain;
            }
        }
        Arc::clone(&self.global)
    }

    /// Whether [`Self::resolve`] finds one that is configured and on.
    pub async fn serves(&self, team: Option<&str>) -> bool {
        self.resolve(team).await.usable().await.is_some()
    }

    /// The brain a step of a workflow of `team` reaches. It can never be
    /// another team's.
    pub async fn for_step(&self, team: Option<&str>, brain: &BrainRef) -> Result<Arc<Brain>> {
        let brain = match brain {
            BrainRef::Team => self.resolve(team).await,
            BrainRef::Global => Arc::clone(&self.global),
            BrainRef::Of(id) if team == Some(id) => self.team(id).await,
            BrainRef::Server => {
                return Err(Error::Invalid(
                    "brain 'server' is for the server-wide phases of gbrain's maintenance only".into(),
                ));
            }
            BrainRef::Of(id) => {
                return Err(Error::Forbidden(format!(
                    "brain '{id}' is not this workflow's: use 'team' (default), 'global' or the workflow's team id"
                )));
            }
        };
        if brain.usable().await.is_none() {
            return Err(Error::Invalid(format!("gbrain brain '{}' is not configured", brain.id())));
        }
        Ok(brain)
    }

    /// The global brain, then those of teams by id, configured or not, each
    /// with its [`Brain::server`].
    async fn all(&self) -> Result<Vec<(Arc<Brain>, Option<String>)>> {
        let mut teams = self.teams.list().await?;
        teams.sort_by(|a, b| a.id.cmp(&b.id));
        let teams = teams.into_iter().map(|t| self.of_team(TeamOf { id: t.id, name: Some(t.name) }));
        let brains: Vec<_> = std::iter::once(Arc::clone(&self.global)).chain(teams).collect();
        let servers = futures::future::join_all(brains.iter().map(|brain| brain.server())).await;
        Ok(brains.into_iter().zip(servers).collect())
    }

    /// Every brain with settings that can be used, and its server.
    pub(super) async fn usable(&self) -> Result<Vec<(Arc<Brain>, String)>> {
        Ok(self.all().await?.into_iter().filter_map(|(brain, server)| Some((brain, server?))).collect())
    }

    /// Every configured brain and its server; `None` while its settings cannot
    /// be used. An error when it is unknown whether a brain is configured.
    pub(super) async fn configured(&self) -> Result<Vec<(Arc<Brain>, Option<String>)>> {
        let mut found = Vec::new();
        for (brain, server) in self.all().await? {
            if server.is_some() || brain.is_set().await? {
                found.push((brain, server));
            }
        }
        Ok(found)
    }

    /// The namespace agents of `team`'s workflows write under; `None` without
    /// a brain.
    pub async fn write_namespace(&self, team: Option<&str>) -> Option<String> {
        let active = self.resolve(team).await.usable().await?;
        Some(active.write_namespace.clone())
    }

    /// Turn gbrain on or off, for every team; the settings stay.
    pub async fn turn(&self, on: bool, actor: Option<&str>) -> Result<()> {
        self.global.turn(on, actor).await?;
        for (brain, _) in self.all().await? {
            brain.invalidate().await;
        }
        Ok(())
    }

    /// Whether there is any brain at all.
    pub async fn any_configured(&self) -> bool {
        if self.global.is_off().await.unwrap_or_default() {
            return false;
        }
        if self.global.usable().await.is_some() || !self.shared.config.teams.is_empty() {
            return true;
        }
        let Some(settings) = &self.shared.settings else { return false };
        settings
            .list()
            .await
            .is_ok_and(|docs| docs.iter().any(|doc| doc.id.starts_with("gbrain:team:") && !doc.text("url").is_empty()))
    }

    /// The configured brains among the global one and those of `teams`
    /// (`None` = all teams), each with its status.
    pub async fn list(&self, teams: Option<&[String]>) -> Result<Vec<BrainInfo>> {
        let mut brains = vec![Arc::clone(&self.global)];
        match teams {
            None => {
                let teams = self.teams.list().await?.into_iter();
                brains.extend(teams.map(|t| self.of_team(TeamOf { id: t.id, name: Some(t.name) })));
            }
            Some(ids) => brains.extend(futures::future::join_all(ids.iter().map(|id| self.team(id))).await),
        }
        let found = futures::future::join_all(brains.iter().map(|brain| info(brain))).await;
        let found: Result<Vec<_>> = found.into_iter().collect();
        Ok(found?.into_iter().flatten().collect())
    }

    /// Time limit of a step's call.
    pub(super) fn step_timeout(&self) -> Duration {
        self.shared.config.maintenance_timeout
    }

    /// The slug prefixes that may be granted besides the namespace.
    pub(super) fn write_prefixes(&self) -> &[String] {
        &self.shared.config.write_prefixes_allowed
    }

    /// Refuse an operation that `gbrain_call` steps may not use.
    pub(super) fn check_operation(&self, operation: &str) -> Result<()> {
        let configured = &self.shared.config.call_operations;
        let mut allowed: Vec<&str> = match configured.is_empty() {
            true => EXECUTOR_OPERATIONS.into_iter().chain(READ_OPERATIONS).collect(),
            false => configured.iter().map(String::as_str).collect(),
        };
        if allowed.contains(&operation) {
            return Ok(());
        }
        allowed.sort_unstable();
        Err(Error::Invalid(format!(
            "gbrain operation '{operation}' is not allowed on this carrier (allowed: {}; see GBRAIN_CALL_OPERATIONS)",
            allowed.join(", ")
        )))
    }
}

async fn info(brain: &Brain) -> Result<Option<BrainInfo>> {
    if !brain.is_set().await? {
        return Ok(None);
    }
    let active = brain.usable().await;
    let fallback = if brain.is_deployed() { Source::Env } else { Source::Ui };
    let team = brain.team.clone();
    let mut status = brain.status().await;
    if active.is_none() && status.status == Health::NotConfigured {
        status = Status::unavailable("the settings cannot be used");
    }
    Ok(Some(BrainInfo {
        id: brain.id().to_owned(),
        scope: if team.is_some() { "team" } else { GLOBAL },
        name: brain.name(),
        team_id: team.as_ref().map(|t| t.id.clone()),
        team_name: team.and_then(|t| t.name),
        source: active.as_ref().map_or(fallback, |a| a.source),
        status,
        write_namespace: active.map_or_else(|| DEFAULT_NAMESPACE.into(), |a| a.write_namespace.clone()),
    }))
}
