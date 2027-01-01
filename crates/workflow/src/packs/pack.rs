//! Default workflows of an integration, one YAML file each.

use std::path::Path;

use carrier_core::model::{AgentDefinition, BrainAccess, WorkflowDefinition};
use carrier_core::step::Step;
use carrier_core::{Error, Object, Result, Value};
use serde::Deserialize;

use crate::definition::normalize_edges;

fn is_slug(text: &str, max: usize) -> bool {
    let allowed = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit();
    text.len() <= max && text.starts_with(allowed) && text.chars().all(|c| allowed(c) || matches!(c, '-' | '_'))
}

/// The part of a workflow its pack decides; resetting restores it.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct PackDefinition {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub steps: Vec<Step>,
    #[serde(default)]
    pub on_finish: Vec<Step>,
    #[serde(default)]
    pub brain_access: BrainAccess,
    #[serde(default)]
    pub brain_write_prefixes: Vec<String>,
    #[serde(default)]
    pub use_meta_llm: bool,
    #[serde(default)]
    pub use_storage: bool,
    #[serde(default)]
    pub keep_runs: Option<u32>,
    /// Housekeeping fails and runs again at its next time; work somebody waits
    /// for should wait for the quota.
    #[serde(default = "yes")]
    pub fail_on_quota: bool,
}

fn yes() -> bool {
    true
}

impl PackDefinition {
    /// The same part of a stored workflow.
    pub(super) fn of(workflow: &WorkflowDefinition) -> Self {
        let mut steps = workflow.steps.clone();
        normalize_edges(&mut steps);
        Self {
            name: workflow.name.clone(),
            description: workflow.description.clone(),
            steps,
            on_finish: workflow.on_finish.clone(),
            brain_access: workflow.brain_access,
            brain_write_prefixes: workflow.brain_write_prefixes.clone(),
            use_meta_llm: workflow.use_meta_llm,
            use_storage: workflow.use_storage,
            keep_runs: workflow.keep_runs,
            fail_on_quota: workflow.fail_on_quota,
        }
    }

    pub(super) fn is_in(&self, workflow: &WorkflowDefinition) -> bool {
        Self::of(workflow) == *self
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct PackWorkflow {
    pub default_key: String,
    #[serde(deserialize_with = "version")]
    pub pack_version: String,
    /// Whether it is on when first created. Only housekeeping should be.
    #[serde(default)]
    pub enabled: bool,
    /// There is one for all scopes on one server, not one per scope (see
    /// [`super::IntegrationScopes::server_of`]).
    #[serde(default)]
    pub per_server: bool,
    /// The default workflow whose earlier versions did this work too: when it is
    /// reset while it is on, this one is switched on, so that nothing stops.
    #[serde(default)]
    pub split_from: Option<String>,
    /// An installed earlier version stays as it is when a setup is applied that
    /// can do with it: this one starts other agents, so somebody has to ask for
    /// it by recreating the workflow.
    #[serde(default)]
    pub keeps_earlier: bool,
    #[serde(default)]
    pub ui: Object,
    #[serde(flatten)]
    pub definition: PackDefinition,
}

fn version<'de, D: serde::Deserializer<'de>>(deserializer: D) -> std::result::Result<String, D::Error> {
    Ok(match Value::deserialize(deserializer)? {
        Value::String(text) => text.trim().to_owned(),
        Value::Number(number) => number.to_string(),
        _ => String::new(),
    })
}

impl PackWorkflow {
    pub(super) fn parse(text: &str) -> Result<Self> {
        let invalid = |what: String| Err(Error::Invalid(what));
        let mut workflow: Self = match serde_norway::from_str(text) {
            Ok(workflow) => workflow,
            Err(e) => return invalid(e.to_string()),
        };
        let key = &workflow.default_key;
        if !is_slug(key, 64) {
            return invalid(format!("default_key '{key}' must be lower-case letters, digits, '-' or '_'"));
        }
        if workflow.pack_version.is_empty() {
            return invalid("pack_version is required".into());
        }
        if workflow.definition.steps.is_empty() {
            return invalid("steps must be a non-empty list".into());
        }
        if workflow.definition.name.is_empty() {
            workflow.definition.name.clone_from(key);
        }
        normalize_edges(&mut workflow.definition.steps);
        Ok(workflow)
    }
}

/// The default workflows of one integration and the agents they use.
#[derive(Debug, Clone)]
pub struct Pack {
    pub integration: String,
    pub workflows: Vec<PackWorkflow>,
    pub agents: Vec<AgentDefinition>,
    /// Earlier versions of `workflows`: an installed one that is still like that
    /// was changed by nobody.
    pub earlier: Vec<PackWorkflow>,
    /// Installed by a setup somebody selected (see [`super::setups`]). By
    /// itself carrier creates at most its workflows, switched off (see
    /// [`super::IntegrationScopes::is_deployed`]).
    pub on_request: bool,
}

impl Pack {
    /// A pack that is part of the program: the texts of its workflows and
    /// agents. It is installed on request.
    pub fn embedded(integration: &str, workflows: &[&str], agents: &[&str]) -> Result<Self> {
        let agent = |text: &&str| serde_norway::from_str(text).map_err(|e| Error::Invalid(format!("pack agent: {e}")));
        Ok(Self {
            integration: integration.to_owned(),
            workflows: workflows.iter().map(|text| PackWorkflow::parse(text)).collect::<Result<_>>()?,
            agents: agents.iter().map(agent).collect::<Result<_>>()?,
            earlier: Vec::new(),
            on_request: true,
        })
    }

    /// With `texts`, earlier versions of its workflows.
    pub fn with_earlier(mut self, texts: &[&str]) -> Result<Self> {
        for text in texts {
            let earlier = PackWorkflow::parse(text)?;
            let (key, version) = (&earlier.default_key, &earlier.pack_version);
            let current = self.workflow(key).map(|workflow| &workflow.pack_version);
            if current.is_none_or(|current| current == version) {
                return Err(Error::Invalid(format!(
                    "'{key}' {version} is no earlier version of a workflow of the pack"
                )));
            }
            self.earlier.push(earlier);
        }
        Ok(self)
    }

    /// Read `dir/*.yaml` and `dir/agents/*.yaml`. A malformed file is logged
    /// and left out; `None` when no workflow remains.
    pub fn load(dir: &Path, integration: &str) -> Option<Self> {
        let mut workflows: Vec<PackWorkflow> = Vec::new();
        for (file, text) in yaml_files(dir) {
            match PackWorkflow::parse(&text) {
                Ok(workflow) if workflows.iter().any(|w| w.default_key == workflow.default_key) => {
                    tracing::error!(integration, file, key = %workflow.default_key, "default_key is used twice; skipped");
                }
                Ok(workflow) => workflows.push(workflow),
                Err(error) => tracing::error!(integration, file, %error, "pack workflow skipped"),
            }
        }
        let mut agents = Vec::new();
        for (file, text) in yaml_files(&dir.join("agents")) {
            match serde_norway::from_str(&text) {
                Ok(agent) => agents.push(agent),
                Err(error) => tracing::error!(integration, file, %error, "pack agent skipped"),
            }
        }
        (!workflows.is_empty()).then(|| Self {
            integration: integration.to_owned(),
            workflows,
            agents,
            earlier: Vec::new(),
            on_request: false,
        })
    }

    pub(super) fn workflow(&self, key: &str) -> Option<&PackWorkflow> {
        self.workflows.iter().find(|workflow| workflow.default_key == key)
    }

    /// Value of `managed_by` on workflows and agents this pack created.
    pub(super) fn managed_by(&self) -> String {
        format!("integration:{}", self.integration)
    }
}

/// Name and text of the YAML files in `dir`, by name.
fn yaml_files(dir: &Path) -> Vec<(String, String)> {
    let Ok(entries) = std::fs::read_dir(dir) else { return Vec::new() };
    let paths = entries.filter_map(|entry| Some(entry.ok()?.path()));
    let mut files: Vec<(String, String)> = paths
        .filter(|path| path.extension().is_some_and(|e| e == "yaml"))
        .filter_map(|path| {
            let name = path.file_name()?.to_string_lossy().into_owned();
            match std::fs::read_to_string(&path) {
                Ok(text) => Some((name, text)),
                Err(error) => {
                    tracing::error!(file = name, %error, "pack file skipped");
                    None
                }
            }
        })
        .collect();
    files.sort();
    files
}
