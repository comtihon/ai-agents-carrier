//! What needs an integration, and turning one off without losing its settings.

use axum::extract::{Extension, State};
use carrier_core::integrations::McpAuth;
use carrier_core::model::{AgentAddon, AgentDefinition, BrainAccess, Caller, ServerSetting, WorkflowDefinition};
use carrier_core::step::Step;
use carrier_core::{Error, Result, Value};
use carrier_integrations::shared::settings::Source;
use serde::{Deserialize, Serialize};

use super::{seed, super_admin, Integrations, Parts};
use crate::app::Services;
use crate::http::{ApiResult, App, Json, Param, Routes, User};
use crate::routes::answer;

pub(super) fn routes() -> Routes {
    Routes::default()
        .get("/integrations/{integration}/dependents", get)
        .put("/integrations/{integration}/enabled", turn)
}

/// The integrations with settings.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Name {
    GitHub,
    Sentry,
    Gbrain,
}

impl Name {
    fn parse(name: &str) -> Result<Self> {
        match name {
            "github" => Ok(Self::GitHub),
            "sentry" => Ok(Self::Sentry),
            "gbrain" => Ok(Self::Gbrain),
            _ => Err(Error::NotFound(format!("there is no integration '{name}' with settings"))),
        }
    }

    fn id(self) -> &'static str {
        match self {
            Self::GitHub => "github",
            Self::Sentry => "sentry",
            Self::Gbrain => "gbrain",
        }
    }

    async fn is_off(self, parts: &Parts) -> Result<bool> {
        match self {
            Self::GitHub => parts.github.is_off().await,
            Self::Sentry => parts.sentry.is_off().await,
            Self::Gbrain => parts.brains.global().is_off().await,
        }
    }

    async fn source(self, parts: &Parts) -> Result<Option<Source>> {
        match self {
            Self::GitHub => parts.github.source().await,
            Self::Sentry => parts.sentry.source().await,
            Self::Gbrain => parts.brains.global().source().await,
        }
    }

    async fn turn(self, parts: &Parts, on: bool, actor: Option<&str>) -> Result<()> {
        match self {
            Self::GitHub => parts.github.turn(on, actor).await,
            Self::Sentry => parts.sentry.turn(on, actor).await,
            Self::Gbrain => parts.brains.turn(on, actor).await,
        }
    }

    /// Whether the MCP server called `server` works through this integration.
    fn serves(self, parts: &Parts, server: &str) -> bool {
        match self {
            Self::GitHub => parts.mcp.get(server).is_some_and(|known| known.server.auth == McpAuth::GithubApp),
            // Agents reach gbrain by `brain_access`.
            Self::Sentry | Self::Gbrain => false,
        }
    }

    fn why_step(self, parts: &Parts, step: &Step) -> Option<String> {
        // `github`, `github_trigger`, `gbrain_call`, …; GitHub is the only host `git` can read from.
        let is_git = self == Self::GitHub && step.kind == "git";
        if is_git || step.kind.split(['_', '-']).next() == Some(self.id()) {
            return Some(format!("step '{}' ({})", step.id, step.kind));
        }
        let tool = step.config.get("tool").and_then(Value::as_str).filter(|_| step.kind == "mcp")?;
        let server = parts.tools.server_of(tool).filter(|server| self.serves(parts, server))?;
        Some(format!("step '{}' (MCP server {server})", step.id))
    }

    fn why_workflow(self, parts: &Parts, workflow: &WorkflowDefinition) -> Option<String> {
        let steps = workflow.steps.iter().chain(&workflow.on_finish);
        let step = steps.into_iter().find_map(|step| self.why_step(parts, step));
        let owned = || (workflow.integration.as_deref() == Some(self.id())).then(|| "comes with it".to_owned());
        step.or_else(owned).or_else(|| self.why_memory(workflow.brain_access))
    }

    fn why_memory(self, access: BrainAccess) -> Option<String> {
        (self == Self::Gbrain && access != BrainAccess::None).then(|| "uses the shared memory".to_owned())
    }

    fn why_agent(self, parts: &Parts, agent: &AgentDefinition) -> Option<String> {
        let servers = agent.addons.iter().filter_map(|addon| match addon {
            AgentAddon::Mcp { servers, .. } => Some(servers),
            _ => None,
        });
        let used = servers.flatten().filter(|(_, setting)| **setting != ServerSetting::Enabled(false));
        let mut used = used.map(|(name, _)| name).filter(|name| self.serves(parts, name));
        let works_on_git = self == Self::GitHub && agent.capabilities.git.is_some();
        used.next()
            .map(|name| format!("MCP server {name}"))
            .or_else(|| works_on_git.then(|| "works on git".to_owned()))
            .or_else(|| self.why_memory(agent.brain_access))
    }
}

#[derive(Serialize)]
struct Dependent {
    id: String,
    name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    enabled: Option<bool>,
    reason: String,
}

#[derive(Serialize)]
struct Dependents {
    name: &'static str,
    configured: bool,
    enabled: bool,
    /// Whether `DELETE` removes it; not when the deployment sets it.
    deletable: bool,
    why_not: Option<&'static str>,
    workflows: Vec<Dependent>,
    agents: Vec<Dependent>,
}

async fn describe(app: &Services, parts: &Parts, caller: &Caller, name: Name) -> Result<Dependents> {
    let source = name.source(parts).await?;
    let why_not = match source {
        None => Some("it is not configured"),
        Some(Source::Env) => Some("the deployment sets it up: turn it off instead"),
        Some(Source::Ui) => None,
    };
    let workflows = app.workflows.list(caller).await?;
    let agents = app.agents.list(caller).await?;
    Ok(Dependents {
        name: name.id(),
        configured: source.is_some(),
        enabled: !name.is_off(parts).await?,
        deletable: why_not.is_none(),
        why_not,
        workflows: workflows
            .into_iter()
            .filter_map(|workflow| {
                let reason = name.why_workflow(parts, &workflow)?;
                Some(Dependent { id: workflow.id, name: workflow.name, enabled: Some(workflow.enabled), reason })
            })
            .collect(),
        agents: agents
            .into_iter()
            .filter_map(|agent| {
                let reason = name.why_agent(parts, &agent)?;
                Some(Dependent { id: agent.id, name: agent.name, enabled: None, reason })
            })
            .collect(),
    })
}

async fn get(
    State(app): App,
    User(caller): User,
    Extension(parts): Integrations,
    Param(name): Param<String>,
) -> ApiResult {
    super_admin(&caller)?;
    answer(describe(&app, &parts, &caller, Name::parse(&name)?).await?)
}

#[derive(Deserialize)]
struct Switch {
    enabled: bool,
}

async fn turn(
    State(app): App,
    User(caller): User,
    Extension(parts): Integrations,
    Param(name): Param<String>,
    Json(body): Json<Switch>,
) -> ApiResult {
    let actor = super_admin(&caller)?;
    let name = Name::parse(&name)?;
    name.turn(&parts, body.enabled, actor.as_deref()).await?;
    if body.enabled {
        seed(&app).await;
    }
    answer(describe(&app, &parts, &caller, name).await?)
}

/// After the settings of an integration were deleted: a new one of that name
/// starts out turned on. What the deployment sets stays as it was.
pub(super) async fn deleted(parts: &Parts, name: &str) -> Result<()> {
    let name = Name::parse(name)?;
    if name.source(parts).await?.is_none() && name.is_off(parts).await? {
        name.turn(parts, true, None).await?;
    }
    Ok(())
}
