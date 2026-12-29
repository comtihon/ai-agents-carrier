//! What a repository file holds of an item.

use carrier_agents::model::{Runner, RuntimePool};
use carrier_core::model::{AgentDefinition, ItemSource, Owned, WorkflowDefinition};
use carrier_core::{json, Error, Object, Result, Value};
use carrier_workflow::definition::normalize_edges;

/// Fields a file cannot set: ownership, sharing and the server's own marks.
pub(super) const SERVER_FIELDS: [&str; 18] = [
    "visibility",
    "owner_id",
    "owner_name",
    "team_id",
    "team_name",
    "grants",
    "granted_access",
    "source",
    "builtin",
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
sourced!(AgentDefinition, WorkflowDefinition, RuntimePool, Runner);

/// An item that is edited in carrier and written back: agents and workflows.
pub trait RepoItem: Sourced {
    /// Fields whose change alone does not concern the repository.
    const LOCAL: &'static [&'static str];

    /// Take over what belongs to this carrier, not to the repository.
    fn keep_local(&mut self, stored: &Self);
}

impl RepoItem for AgentDefinition {
    const LOCAL: &'static [&'static str] = &["max_concurrency"];

    fn keep_local(&mut self, stored: &Self) {
        self.max_concurrency = stored.max_concurrency;
    }
}

impl RepoItem for WorkflowDefinition {
    const LOCAL: &'static [&'static str] = &["ui", "max_concurrency"];

    fn keep_local(&mut self, stored: &Self) {
        self.enabled = stored.enabled;
        self.max_concurrency = stored.max_concurrency;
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
    let document = document(item)?;
    if path.to_lowercase().ends_with(".json") {
        let text = serde_json::to_string_pretty(&document).map_err(Error::internal)?;
        return Ok(format!("{text}\n").into_bytes());
    }
    serde_norway::to_string(&document).map(String::into_bytes).map_err(Error::internal)
}
