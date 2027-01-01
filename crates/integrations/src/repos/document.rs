//! What a repository file holds of an item.

use carrier_agents::model::{Runner, RuntimePool};
use carrier_core::model::{AgentDefinition, ItemSource, Owned, WorkflowDefinition};
use carrier_core::{json, Error, Object, Result, Value};
use carrier_net::jws;
use carrier_steps::scripts::ScriptDefinition;
use carrier_workflow::definition::normalize_edges;

use super::model::RepoMode;
use crate::shared::signature::hex;

/// Fields a file cannot set: ownership, sharing and the server's own marks.
pub(super) const SERVER_FIELDS: [&str; 19] = [
    "visibility",
    "owner_id",
    "owner_name",
    "team_id",
    "team_name",
    "grants",
    "granted_access",
    "source",
    "builtin",
    "capabilities",
    "integration",
    "managed_by",
    "default_key",
    "pack_version",
    "awaits_setup",
    "readonly",
    "created_at",
    "updated_at",
    "cursor",
];

/// Something a repository can bring.
pub trait Sourced: Owned {
    /// The file it comes from.
    fn source(&self) -> Option<&ItemSource>;
    /// Mark it as coming from there; `None` makes it an ordinary item.
    fn set_source(&mut self, source: Option<ItemSource>);
}

macro_rules! sourced {
    ($($item:ty),*) => {$(
        impl Sourced for $item {
            fn source(&self) -> Option<&ItemSource> {
                self.source.as_ref()
            }
            fn set_source(&mut self, source: Option<ItemSource>) {
                self.source = source;
            }
        }
    )*};
}
sourced!(AgentDefinition, WorkflowDefinition, ScriptDefinition, RuntimePool, Runner);

/// An item that is edited in carrier and written back.
pub trait RepoItem: Sourced {
    /// The folder of its files.
    const FOLDER: &'static str;
    /// Fields whose change alone does not concern the repository.
    const LOCAL: &'static [&'static str];

    /// Take over what belongs to this carrier, not to the repository.
    fn keep_local(&mut self, stored: &Self);

    /// Comes with carrier or with an integration, so every carrier has it.
    fn shipped(&self) -> bool;

    /// What only a backup says about it, besides who sees it.
    fn local_fields(&self) -> Object {
        Object::new()
    }

    /// Take [`Self::local_fields`] back from a file. `enable`: also switch on
    /// what was on.
    fn restore_local(&mut self, file: &Object, enable: bool) {
        let _ = (file, enable);
    }
}

impl RepoItem for AgentDefinition {
    const FOLDER: &'static str = "agents";
    const LOCAL: &'static [&'static str] = &["max_concurrency"];

    fn keep_local(&mut self, stored: &Self) {
        self.max_concurrency = stored.max_concurrency;
    }

    fn shipped(&self) -> bool {
        self.is_shipped()
    }
}

impl RepoItem for WorkflowDefinition {
    const FOLDER: &'static str = "workflows";
    const LOCAL: &'static [&'static str] = &["ui", "max_concurrency"];

    fn keep_local(&mut self, stored: &Self) {
        self.enabled = stored.enabled;
        self.max_concurrency = stored.max_concurrency;
    }

    fn shipped(&self) -> bool {
        self.readonly || self.managed_by.is_some()
    }

    fn local_fields(&self) -> Object {
        let mut fields = Object::from_iter([("enabled".to_owned(), json!(self.enabled))]);
        // Limits who sees it.
        fields.extend(self.integration.as_ref().map(|name| ("integration".to_owned(), json!(name))));
        fields
    }

    fn restore_local(&mut self, file: &Object, enable: bool) {
        self.enabled = enable && file.get("enabled") == Some(&Value::Bool(true));
        self.integration = file.get("integration").and_then(Value::as_str).map(str::to_owned);
    }
}

impl RepoItem for ScriptDefinition {
    const FOLDER: &'static str = "scripts";
    const LOCAL: &'static [&'static str] = &[];

    fn keep_local(&mut self, _: &Self) {}

    fn shipped(&self) -> bool {
        false
    }
}

/// The fields of `item` that differ from the defaults, without those of the
/// server.
fn document<T: RepoItem>(item: &T) -> Result<Object> {
    let fields = |item: &T| match serde_json::to_value(item) {
        Ok(Value::Object(fields)) => Ok(fields),
        Ok(_) => Err(Error::internal("a definition is not an object")),
        Err(error) => Err(Error::internal(error)),
    };
    let blank = serde_json::from_value(json!({"id": item.id()})).map_err(Error::internal)?;
    let defaults = fields(&blank)?;
    let mut document = fields(item)?;
    document.retain(|name, value| {
        // Whether a workflow is on is this carrier's business.
        let local = SERVER_FIELDS.contains(&name.as_str()) || name == "enabled";
        name == "id" || !(local || defaults.get(name) == Some(value))
    });
    for list in ["steps", "on_finish"] {
        let steps = document.get_mut(list).and_then(Value::as_array_mut).into_iter().flatten();
        for step in steps.filter_map(Value::as_object_mut) {
            // Set on save for the code next to it.
            if step.get("code").and_then(Value::as_str).is_some_and(|code| !code.trim().is_empty()) {
                step.shift_remove("script_id");
            }
        }
    }
    Ok(document)
}

/// A comparable form of a definition: what writing it back would change.
pub(super) fn canonical<T: RepoItem>(item: &T) -> Result<Object> {
    let mut document = document(item)?;
    for field in T::LOCAL {
        document.shift_remove(*field);
    }
    if let Some(steps) = document.get_mut("steps") {
        let mut typed = serde_json::from_value::<Vec<_>>(steps.take()).map_err(Error::internal)?;
        normalize_edges(&mut typed);
        *steps = json!(typed);
    }
    Ok(document)
}

/// The content of the file at `path`.
pub(super) fn render<T: RepoItem>(item: &T, path: &str) -> Result<Vec<u8>> {
    write(&document(item)?, path)
}

/// What a repository of `mode` keeps of an item. A backup also says who sees it
/// and whether it is on, so that it can be restored as it was.
pub(super) fn exported<T: RepoItem>(item: &T, mode: RepoMode) -> Result<Object> {
    let mut document = document(item)?;
    if mode == RepoMode::Backup {
        let ownership = item.ownership();
        document.insert("visibility".into(), json!(ownership.visibility));
        document.extend(ownership.team_id.as_ref().map(|team| ("team_id".to_owned(), json!(team))));
        document.extend(item.local_fields());
    }
    Ok(document)
}

/// Changes whenever a repository of `mode` has to hear of a change.
pub(super) fn digest<T: RepoItem>(item: &T, mode: RepoMode) -> Result<String> {
    // The two hold different things, so one never passes for the other.
    let (name, document) = match mode {
        RepoMode::Backup => ("backup", exported(item, mode)?),
        _ => ("both", canonical(item)?),
    };
    let text = serde_json::to_string(&document).map_err(Error::internal)?;
    Ok(format!("{name}:{}", hex(&jws::sha256(text))))
}

/// A document as the content of the file at `path`.
pub(super) fn write(document: &Object, path: &str) -> Result<Vec<u8>> {
    if path.to_lowercase().ends_with(".json") {
        let text = serde_json::to_string_pretty(document).map_err(Error::internal)?;
        return Ok(format!("{text}\n").into_bytes());
    }
    serde_norway::to_string(document).map(String::into_bytes).map_err(Error::internal)
}
