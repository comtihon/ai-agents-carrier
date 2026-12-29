//! From the files of one commit to checked items. No I/O.
//!
//! Whoever can push to a repository changes what carrier runs, so an untrusted
//! one may bring nothing that executes code or widens access.

use std::collections::{BTreeMap, BTreeSet};

use carrier_auth::identity::{jwk_thumbprint, normalize_public_jwk};
use carrier_core::model::{AgentDefinition, AgentProtocol, BrainAccess, RuntimeKind, WorkflowDefinition};
use carrier_core::step::Step;
use carrier_core::{json, Error, Object, Result, Value};
use carrier_steps::scripts::ScriptDefinition;
use granit_parser::{Event, Parser};
use serde::de::DeserializeOwned;
use serde::Deserialize;

use super::document::SERVER_FIELDS;
use super::git::File;
use super::model::{DefinitionRepo, RepoProblem};
use crate::gbrain;
use crate::shared::json::{cut, text};
use crate::shared::signature::hex;

/// File types that are read.
pub(super) const SUFFIXES: [&str; 3] = [".yaml", ".yml", ".json"];
/// Step types an untrusted repository may not bring, at any depth.
const CODE_STEPS: [&str; 2] = ["python", "execute"];

/// An item and the file it comes from.
#[derive(Debug, Clone)]
pub(super) struct Parsed<T> {
    pub path: String,
    pub blob: String,
    pub item: T,
    /// The file as it is, with the fields a repository has no say in.
    pub file: Object,
}

/// A runtime pool as a file describes it.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct PoolSpec {
    pub id: String,
    pub name: String,
    pub description: Option<String>,
    pub members: Vec<String>,
}

/// A machine as a file describes it.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct RunnerSpec {
    pub name: String,
    pub thumbprint: String,
    pub labels: BTreeMap<String, String>,
    pub agent_concurrency: BTreeMap<String, u32>,
}

/// Everything a commit defines, and why some files define nothing.
#[derive(Debug, Default)]
pub(super) struct Definitions {
    pub agents: Vec<Parsed<AgentDefinition>>,
    pub scripts: Vec<Parsed<ScriptDefinition>>,
    pub workflows: Vec<Parsed<WorkflowDefinition>>,
    pub pools: Vec<Parsed<PoolSpec>>,
    pub runners: Vec<Parsed<RunnerSpec>>,
    pub problems: Vec<RepoProblem>,
}

/// The id of a repository's runner, known before the machine connects.
pub(super) fn runner_id(repo_id: &str, name: &str) -> String {
    let digest = hex(&carrier_net::jws::sha256(format!("{repo_id}:{name}")));
    format!("rnr-{}", &digest[..10])
}

fn invalid<T>(message: impl Into<String>) -> Result<T> {
    Err(Error::Invalid(message.into()))
}

/// The folder directly under `root` that holds `path`.
fn folder<'a>(path: &'a str, root: &str) -> Option<&'a str> {
    let relative = if root.is_empty() { path } else { path.strip_prefix(root)?.strip_prefix('/')? };
    let (folder, file) = relative.split_once('/')?;
    (!file.contains('/')).then_some(folder)
}

/// An alias lets a small file expand into gigabytes.
fn refuse_aliases(yaml: &str) -> Result<()> {
    for event in Parser::new_from_str(yaml) {
        match event {
            Ok((Event::Alias { .. }, _)) => return invalid("does not parse: YAML aliases are not allowed"),
            Ok(_) => {}
            Err(error) => return invalid(format!("does not parse: {}", cut(&error.to_string(), 200))),
        }
    }
    Ok(())
}

fn load(path: &str, content: &[u8]) -> Result<Object> {
    let Ok(content) = std::str::from_utf8(content) else { return invalid("not UTF-8 text") };
    let parsed: Result<Value, String> = if path.to_lowercase().ends_with(".json") {
        serde_json::from_str(content).map_err(|e| e.to_string())
    } else {
        refuse_aliases(content)?;
        serde_norway::from_str(content).map_err(|e| e.to_string())
    };
    match parsed {
        Ok(Value::Object(fields)) => Ok(fields),
        Ok(_) => invalid("must be a mapping (one item per file)"),
        Err(error) => invalid(format!("does not parse: {}", cut(error.lines().next().unwrap_or_default(), 200))),
    }
}

pub(super) fn is_name(name: &str, longest: usize) -> bool {
    let allowed = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-');
    name.len() <= longest && name.starts_with(|c: char| c.is_ascii_alphanumeric()) && name.chars().all(allowed)
}

fn item_id(fields: &Object) -> Result<String> {
    match fields.get("id").and_then(Value::as_str) {
        Some(id) if is_name(id, 128) => Ok(id.to_owned()),
        _ => invalid("needs an `id`: letters, digits, '.', '_' or '-', at most 128 characters"),
    }
}

fn typed<T: DeserializeOwned>(mut fields: Object) -> Result<T> {
    fields.retain(|name, _| !SERVER_FIELDS.contains(&name.as_str()));
    serde_json::from_value(Value::Object(fields)).or_else(|e| invalid(format!("invalid: {}", cut(&e.to_string(), 300))))
}

/// Where the files come from, beyond the settings of the repository.
#[derive(Debug, Default)]
pub(super) struct Origin {
    /// Carrier wrote them itself, and an administrator asks for them back.
    pub backup: bool,
    /// Agent ids with the machine and the pool each has already. Naming these
    /// again gives nobody anything.
    pub places: BTreeMap<String, (Option<String>, Option<String>)>,
}

/// What the other files of the repository offer to its agents.
struct Machines {
    runners: BTreeMap<String, String>,
    pools: BTreeSet<String>,
}

fn agent(mut fields: Object, repo: &DefinitionRepo, machines: &Machines, origin: &Origin) -> Result<AgentDefinition> {
    let id = item_id(&fields)?;
    let named = |fields: &Object, name: &str| fields.get(name).map(text).filter(|t| !t.is_empty());
    // An id could name somebody's private machine or pool.
    let place = origin.places.get(&id);
    let kept_runner = |runner: &String| origin.backup || place.is_some_and(|(kept, _)| kept.as_ref() == Some(runner));
    let kept_pool = |pool: &String| origin.backup || place.is_some_and(|(_, kept)| kept.as_ref() == Some(pool));
    if named(&fields, "runner_id").is_some_and(|runner| !kept_runner(&runner)) {
        return invalid("use `runner: <name>` (a runner of this repository), not runner_id");
    }
    if let Some(pool) = named(&fields, "pool_id").filter(|pool| !(machines.pools.contains(pool) || kept_pool(pool))) {
        return invalid(format!("pool_id '{pool}' is not a pool of this repository"));
    }
    if let Some(name) = fields.shift_remove("runner").filter(|name| !name.is_null()).map(|name| text(&name)) {
        let Some(id) = machines.runners.get(&name) else {
            return invalid(format!("names runner '{name}', which is not a runner of this repository"));
        };
        fields.insert("runner_id".into(), json!(id));
        fields.entry("default_runtime").or_insert_with(|| json!("runner"));
    }
    let mut agent: AgentDefinition = typed(fields)?;
    match agent.default_runtime {
        RuntimeKind::Runner if agent.runner_id.is_none() => {
            return invalid("default_runtime 'runner' needs `runner` (a runner of this repository)");
        }
        RuntimeKind::Pool if agent.pool_id.is_none() => return invalid("default_runtime 'pool' needs `pool_id`"),
        RuntimeKind::Runner | RuntimeKind::Pool => agent.protocol = AgentProtocol::Acp,
        RuntimeKind::Local | RuntimeKind::Docker | RuntimeKind::K8s => {}
    }
    if !repo.trusted {
        let set = |field: &Option<String>| field.as_ref().is_some_and(|f| !f.is_empty());
        let in_container = matches!(agent.default_runtime, RuntimeKind::Docker | RuntimeKind::K8s);
        if in_container || set(&agent.image) || set(&agent.helm_chart) || !agent.helm_values.is_empty() {
            return invalid("docker/k8s agents (image, helm chart) need a trusted repository");
        }
        refuse_memory(agent.brain_access)?;
    }
    Ok(agent)
}

fn refuse_memory(access: BrainAccess) -> Result<()> {
    if access == BrainAccess::None {
        return Ok(());
    }
    invalid("brain_access needs a trusted repository")
}

/// The type of a step and of every part within it.
fn step_types(step: &Step) -> Vec<String> {
    fn parts_of(fields: &Object, found: &mut Vec<String>) {
        for part in fields.get("parts").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_object) {
            found.extend(part.get("type").map(text));
            parts_of(part, found);
        }
    }
    let mut found = vec![step.kind.clone()];
    parts_of(&step.config, &mut found);
    found
}

fn script(fields: Object, repo: &DefinitionRepo) -> Result<ScriptDefinition> {
    item_id(&fields)?;
    if !repo.trusted {
        return invalid("scripts need a trusted repository");
    }
    let script: ScriptDefinition = typed(fields)?;
    if script.name.trim().is_empty() || script.code.trim().is_empty() {
        return invalid("a script needs `name` and `code`");
    }
    Ok(script)
}

fn workflow(mut fields: Object, repo: &DefinitionRepo, origin: &Origin) -> Result<WorkflowDefinition> {
    item_id(&fields)?;
    // Off unless the file says so: the triggers of a shared workflow must not
    // fire just because a repository was connected.
    let on = fields.get("enabled") == Some(&Value::Bool(true));
    fields.insert("enabled".into(), json!(on));
    let workflow: WorkflowDefinition = typed(fields)?;
    let types: BTreeSet<String> = workflow.steps.iter().chain(&workflow.on_finish).flat_map(step_types).collect();
    if !origin.backup && types.iter().any(|kind| gbrain::STEP_TYPES.contains(&kind.as_str())) {
        return invalid("integration steps (gbrain) come from the integration packs, not from repositories");
    }
    if !repo.trusted {
        let code: Vec<_> = types.iter().map(String::as_str).filter(|kind| CODE_STEPS.contains(kind)).collect();
        if !code.is_empty() {
            return invalid(format!("{} steps need a trusted repository", code.join(", ")));
        }
        refuse_memory(workflow.brain_access)?;
    }
    Ok(workflow)
}

fn pool(fields: &Object) -> Result<PoolSpec> {
    let id = item_id(fields)?;
    let shown = |name: &str, longest: usize| {
        fields.get(name).map(text).filter(|t| !t.is_empty()).map(|t| t.chars().take(longest).collect::<String>())
    };
    let members = fields.get("members").filter(|m| !m.is_null()).cloned().unwrap_or_else(|| json!([]));
    let Ok(listed) = Vec::<String>::deserialize(members) else {
        return invalid("`members` must be a list of agent ids");
    };
    let mut members = Vec::new();
    for member in listed {
        if !members.contains(&member) {
            members.push(member);
        }
    }
    Ok(PoolSpec {
        name: shown("name", 120).unwrap_or_else(|| id.clone()),
        id,
        description: shown("description", 2000),
        members,
    })
}

fn runner(fields: &Object, repo: &DefinitionRepo) -> Result<RunnerSpec> {
    if !repo.trusted {
        return invalid("runners need a trusted repository");
    }
    let given = |name: &str| fields.get(name).filter(|value| !value.is_null());
    let Some(name) = given("name").and_then(Value::as_str).filter(|name| is_name(name, 80)) else {
        return invalid("needs a `name`: letters, digits, '.', '_' or '-', at most 80 characters");
    };
    let listed = given("device_key_thumbprint").map(text);
    let thumbprint = match given("device_key") {
        Some(key) => {
            let key = key.as_object().cloned().unwrap_or_default();
            let key = normalize_public_jwk(&key).or_else(|e| invalid(format!("device_key: {e}")))?;
            let computed = jwk_thumbprint(&key)?;
            if listed.is_some_and(|listed| listed != computed) {
                return invalid("device_key_thumbprint does not match device_key");
            }
            computed
        }
        None => listed.unwrap_or_default(),
    };
    let encoded = thumbprint.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'));
    if !encoded || !(40..=64).contains(&thumbprint.len()) {
        return invalid("needs `device_key` (public P-256 JWK) or `device_key_thumbprint`");
    }
    let labels = given("labels").cloned().unwrap_or_else(|| json!({}));
    let Ok(labels) = serde_json::from_value(labels) else { return invalid("`labels` must map strings to strings") };
    let limits = given("agent_concurrency").cloned().unwrap_or_else(|| json!({}));
    let limits = serde_json::from_value::<BTreeMap<String, u32>>(limits).ok().filter(|l| !l.values().any(|n| *n == 0));
    let Some(agent_concurrency) = limits else {
        return invalid("`agent_concurrency` must map agent names to whole numbers ≥ 1");
    };
    Ok(RunnerSpec { name: name.to_owned(), thumbprint, labels, agent_concurrency })
}

/// Collects the items of one kind; the first file wins an id used twice.
fn collect<T>(
    kind: &str,
    files: Vec<(&File, Object)>,
    problems: &mut Vec<RepoProblem>,
    id: impl Fn(&T) -> &str,
    parse: impl Fn(Object) -> Result<T>,
) -> Vec<Parsed<T>> {
    let mut found: Vec<Parsed<T>> = Vec::new();
    for (file, fields) in files {
        let whole = fields.clone();
        let item = parse(fields).and_then(|item| match found.iter().find(|other| id(&other.item) == id(&item)) {
            Some(other) => invalid(format!("{kind} '{}' is already defined in {}", id(&item), other.path)),
            None => Ok(item),
        });
        match item {
            Ok(item) => found.push(Parsed { path: file.path.clone(), blob: file.blob.clone(), item, file: whole }),
            Err(error) => problems.push(RepoProblem { path: file.path.clone(), error: error.to_string() }),
        }
    }
    found
}

/// Every item of a commit.
pub(super) fn parse(repo: &DefinitionRepo, files: &[File], origin: &Origin) -> Definitions {
    let mut problems = Vec::new();
    let (mut agents, mut workflows, mut scripts) = (Vec::new(), Vec::new(), Vec::new());
    let (mut pools, mut runners) = (Vec::new(), Vec::new());
    let mut files: Vec<&File> = files.iter().collect();
    files.sort_by(|a, b| a.path.cmp(&b.path));
    for file in files {
        let folder = folder(&file.path, repo.path.trim_matches('/'));
        let is_scripts = folder == Some("scripts");
        let list = match folder {
            Some("agents") => &mut agents,
            Some("workflows") => &mut workflows,
            Some("scripts") => &mut scripts,
            Some("pools") => &mut pools,
            Some("runners") => &mut runners,
            _ => continue,
        };
        match load(&file.path, &file.content) {
            // The folder may have been there before carrier read it.
            Ok(fields) if is_scripts && !fields.contains_key("code") => {}
            Ok(fields) => list.push((file, fields)),
            Err(error) => problems.push(RepoProblem { path: file.path.clone(), error: error.to_string() }),
        }
    }
    let runners = collect("runner", runners, &mut problems, |r: &RunnerSpec| &r.name, |fields| runner(&fields, repo));
    let machines = Machines {
        runners: runners.iter().map(|r| (r.item.name.clone(), runner_id(&repo.id, &r.item.name))).collect(),
        pools: pools.iter().filter_map(|(_, fields)| item_id(fields).ok()).collect(),
    };
    let agents =
        collect("agent", agents, &mut problems, |a: &AgentDefinition| &a.id, |f| agent(f, repo, &machines, origin));
    let scripts = collect("script", scripts, &mut problems, |s: &ScriptDefinition| &s.id, |f| script(f, repo));
    let workflows =
        collect("workflow", workflows, &mut problems, |w: &WorkflowDefinition| &w.id, |f| workflow(f, repo, origin));
    let on_runners: BTreeSet<&str> =
        agents.iter().filter(|a| a.item.default_runtime == RuntimeKind::Runner).map(|a| a.item.id.as_str()).collect();
    let checked = |fields: Object| {
        let pool = pool(&fields)?;
        match pool.members.iter().find(|member| !on_runners.contains(member.as_str())) {
            Some(member) => invalid(format!("member '{member}' is not a runner agent of this repository")),
            None => Ok(pool),
        }
    };
    let pools = collect("pool", pools, &mut problems, |p: &PoolSpec| &p.id, checked);
    Definitions { agents, scripts, workflows, pools, runners, problems }
}
