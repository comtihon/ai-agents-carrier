//! An agent definition as clients send it.

use carrier_auth::access::ScopeRequest;
use carrier_core::model::{
    AgentAddon, AgentDefinition, AgentProtocol, BrainAccess, Caller, Permission, RuntimeKind, Visibility,
};
use carrier_core::{Error, Object, Value};
use serde::{Deserialize, Deserializer};

use crate::app::Services;
use crate::sections::AgentSettings;

const RUNTIMES: [(&str, RuntimeKind); 5] = [
    ("local", RuntimeKind::Local),
    ("docker", RuntimeKind::Docker),
    ("k8s", RuntimeKind::K8s),
    ("runner", RuntimeKind::Runner),
    ("pool", RuntimeKind::Pool),
];

pub fn runtime_names() -> [&'static str; 5] {
    RUNTIMES.map(|(name, _)| name)
}

/// Tells `null` from a field that was left out, and refuses 0.
pub(super) fn limit<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<Option<u32>>, D::Error> {
    match Option::<u32>::deserialize(deserializer)? {
        Some(0) => Err(serde::de::Error::custom("Input should be greater than or equal to 1")),
        limit => Ok(Some(limit)),
    }
}

/// In an update, a field in an `Option` that is left out stays as stored
/// unless its comment says otherwise.
#[derive(Clone, Deserialize)]
pub struct AgentBody {
    /// For a new agent only.
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    name: String,
    /// Left out: cleared.
    #[serde(default)]
    description: Option<String>,
    /// Left out: `local`.
    #[serde(default)]
    default_runtime: Option<String>,
    /// Replaced as a whole: a key that is not sent is gone.
    #[serde(default)]
    agent_input: Object,
    /// Left out: cleared.
    #[serde(default)]
    image: Option<String>,
    /// Left out: cleared.
    #[serde(default)]
    helm_chart: Option<String>,
    #[serde(default)]
    helm_values: Object,
    #[serde(default)]
    addons: Option<Vec<Value>>,
    #[serde(default)]
    protocol: Option<AgentProtocol>,
    #[serde(default)]
    acp_agent: Option<String>,
    #[serde(default)]
    runner_id: Option<String>,
    #[serde(default)]
    pool_id: Option<String>,
    #[serde(default)]
    brain_access: Option<BrainAccess>,
    /// `Some(None)`: no limit.
    #[serde(default, deserialize_with = "limit")]
    max_concurrency: Option<Option<u32>>,
    #[serde(default)]
    roles: Option<Vec<String>>,
    #[serde(default)]
    visibility: Option<Visibility>,
    #[serde(default)]
    team_id: Option<String>,
}

pub async fn parse_addons(app: &Services, raw: Vec<Value>) -> Result<Vec<AgentAddon>, Error> {
    let invalid = |why: String| Error::Invalid(format!("invalid addons: {why}"));
    let mut addons = Vec::with_capacity(raw.len());
    for (index, addon) in raw.into_iter().enumerate() {
        let addon = serde_path_to_error::deserialize(addon);
        addons.push(addon.map_err(|e| invalid(format!("{index}.{}: {}", e.path(), e.inner())))?);
    }
    match app.targets.check_addons(&addons).await {
        Err(Error::Invalid(why)) => Err(invalid(why)),
        checked => checked.map(|()| addons),
    }
}

/// Where an agent runs, and how carrier talks to it there.
#[derive(Default)]
pub struct Placement {
    runtime: RuntimeKind,
    protocol: AgentProtocol,
    acp_agent: Option<String>,
    runner_id: Option<String>,
    pool_id: Option<String>,
}

fn filled(text: &Option<String>) -> Option<String> {
    text.clone().filter(|text| !text.is_empty())
}

impl AgentBody {
    fn runtime(&self) -> Result<RuntimeKind, Error> {
        let name = self.default_runtime.as_deref().unwrap_or("local");
        let found = RUNTIMES.iter().find(|(known, _)| *known == name).map(|(_, kind)| *kind);
        let unknown = || format!("Unknown runtime '{name}' (one of {})", runtime_names().join(", "));
        found.ok_or_else(|| Error::BadRequest(unknown()))
    }

    /// The placement the body asks for, unchecked.
    pub fn placement(&self) -> Result<Placement, Error> {
        Ok(Placement {
            runtime: self.runtime()?,
            protocol: self.protocol.unwrap_or_default(),
            acp_agent: filled(&self.acp_agent),
            runner_id: filled(&self.runner_id),
            pool_id: filled(&self.pool_id),
        })
    }

    /// Who is to see the agent.
    pub fn scope(&self) -> ScopeRequest {
        ScopeRequest { visibility: self.visibility, team_id: self.team_id.clone() }
    }

    /// `stored` with what the body says.
    pub async fn apply(
        self,
        app: &Services,
        stored: AgentDefinition,
        place: Placement,
    ) -> Result<AgentDefinition, Error> {
        let addons = match self.addons {
            Some(raw) => parse_addons(app, raw).await?,
            None => stored.addons,
        };
        let roles = match &self.roles {
            Some(roles) => app.admin_settings.get::<AgentSettings>().await?.allowed(roles, &stored.roles)?,
            None => stored.roles,
        };
        let mut agent = AgentDefinition {
            name: self.name,
            description: self.description,
            default_runtime: place.runtime,
            protocol: place.protocol,
            acp_agent: place.acp_agent,
            runner_id: place.runner_id,
            pool_id: place.pool_id,
            agent_input: self.agent_input,
            image: self.image,
            helm_chart: self.helm_chart,
            helm_values: self.helm_values,
            addons,
            brain_access: self.brain_access.unwrap_or(stored.brain_access),
            max_concurrency: self.max_concurrency.unwrap_or(stored.max_concurrency),
            roles,
            ..stored
        };
        // Clients that knew the older places may send it there.
        agent.unify_model();
        Ok(agent)
    }
}

/// Check that the caller may use the machine. A runner executes on somebody's
/// computer, so only those who see it may point an agent at it; whether a pool
/// may be used is checked on save, like any reference.
pub async fn place(app: &Services, caller: &Caller, wanted: Placement) -> Result<Placement, Error> {
    let bad = |why: String| Error::BadRequest(why);
    let protocol = AgentProtocol::Acp;
    match wanted.runtime {
        RuntimeKind::Pool => {
            let id = wanted.pool_id.ok_or_else(|| bad("runtime 'pool' needs pool_id".into()))?;
            if !app.targets.pool_exists(&id).await? {
                return Err(bad(format!("Runtime pool '{id}' not found")));
            }
            Ok(Placement { runtime: wanted.runtime, protocol, pool_id: Some(id), ..Placement::default() })
        }
        RuntimeKind::Runner => {
            let id = wanted.runner_id.as_ref().ok_or_else(|| bad("runtime 'runner' needs runner_id".into()))?;
            let runner = app.targets.runner(caller, id).await?;
            let runner = runner.ok_or_else(|| bad(format!("Runner '{id}' not found")))?;
            if let Some(agent) = wanted.acp_agent.as_ref().filter(|agent| !runner.agents.contains(agent)) {
                return Err(bad(format!("Runner '{}' does not offer agent '{agent}'", runner.name)));
            }
            Ok(Placement { protocol, pool_id: None, ..wanted })
        }
        RuntimeKind::Local | RuntimeKind::Docker | RuntimeKind::K8s => {
            Ok(Placement { runner_id: None, pool_id: None, ..wanted })
        }
    }
}

/// The placement after an update. Someone who does not see the machine may
/// still edit the rest of the agent.
pub async fn place_again(
    app: &Services,
    caller: &Caller,
    stored: &AgentDefinition,
    body: &AgentBody,
) -> Result<Placement, Error> {
    let asked = body.placement()?;
    let runtime = asked.runtime;
    // A client that does not know the protocol knows nothing of the agent on
    // the other side either.
    let old_client = body.protocol.is_none();
    let wanted = Placement {
        protocol: body.protocol.unwrap_or(stored.protocol),
        acp_agent: if old_client { stored.acp_agent.clone() } else { asked.acp_agent },
        runner_id: asked.runner_id.or_else(|| stored.runner_id.clone().filter(|_| runtime == RuntimeKind::Runner)),
        pool_id: asked.pool_id.or_else(|| stored.pool_id.clone()),
        runtime,
    };
    let protocol = AgentProtocol::Acp;
    let same_runner = wanted.runner_id.is_some() && wanted.runner_id == stored.runner_id && old_client;
    if runtime == RuntimeKind::Runner && same_runner {
        return Ok(Placement { protocol, pool_id: None, ..wanted });
    }
    let same_pool = stored.default_runtime == RuntimeKind::Pool && wanted.pool_id == stored.pool_id;
    if runtime == RuntimeKind::Pool && same_pool {
        return Ok(Placement { protocol, acp_agent: None, runner_id: None, ..wanted });
    }
    place(app, caller, wanted).await
}

/// A chart decides what runs in the cluster under carrier's rights. Sending
/// back what is stored, and clearing it, is open to everyone.
pub fn check_helm(caller: &Caller, body: &AgentBody, stored: Option<&AgentDefinition>) -> Result<(), Error> {
    let chart = filled(&body.helm_chart);
    let unchanged =
        stored.is_some_and(|stored| chart == filled(&stored.helm_chart) && body.helm_values == stored.helm_values);
    if (chart.is_none() && body.helm_values.is_empty()) || unchanged || caller.has(Permission::Admin) {
        return Ok(());
    }
    Err(Error::Forbidden("Setting an agent's helm_chart or helm_values requires admin permission.".into()))
}
