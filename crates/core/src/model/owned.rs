//! What the authorization layer needs to know about a definition.

use std::collections::BTreeSet;

use chrono::{DateTime, Utc};

use super::{AgentAddon, AgentDefinition, Document, Ownership, RuntimeKind, WorkflowDefinition, BUILTIN_AGENT_IDS};
use crate::step::Step;
use crate::{Error, Object, Result, Value};

/// The kinds of definition that belong to someone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ResourceKind {
    Agent,
    DataSource,
    Script,
    Workflow,
    Pool,
    Runner,
}

impl ResourceKind {
    /// For messages.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Agent => "agent",
            Self::DataSource => "data source",
            Self::Script => "script",
            Self::Workflow => "workflow",
            Self::Pool => "runtime pool",
            Self::Runner => "runner",
        }
    }

    /// [`Self::label`] at the start of a sentence.
    pub fn title(self) -> String {
        let label = self.label();
        format!("{}{}", label[..1].to_uppercase(), &label[1..])
    }

    /// Members may edit what is shared with their team, not only use it.
    pub const fn team_editable(self) -> bool {
        matches!(self, Self::Workflow)
    }

    /// May be opened to a user or a workflow outside its visibility.
    pub const fn grantable(self) -> bool {
        matches!(self, Self::Agent | Self::DataSource | Self::Workflow)
    }

    /// A user holding a `read_write` grant may edit the definition. On a data
    /// source such a grant only widens which operations may be called.
    pub const fn grant_edits(self) -> bool {
        matches!(self, Self::Agent | Self::Workflow)
    }
}

/// One definition used by another.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reference {
    pub kind: ResourceKind,
    pub id: String,
    /// The operations called, of a data source.
    pub operations: BTreeSet<String>,
}

impl Reference {
    pub fn new(kind: ResourceKind, id: impl Into<String>) -> Self {
        Self { kind, id: id.into(), operations: BTreeSet::new() }
    }
}

/// The facts visibility is decided on.
#[derive(Debug, Clone, Copy)]
pub struct Standing<'a> {
    pub kind: ResourceKind,
    pub ownership: &'a Ownership,
    /// Carrier's own; nobody edits it.
    pub builtin: bool,
    /// The integration whose administrators alone may see it.
    pub integration: Option<&'a str>,
}

/// A definition with an owner and a visibility. With this, a type gets access
/// control, grants and reference checks from `carrier-auth`.
pub trait Owned: Document {
    const RESOURCE: ResourceKind;

    fn ownership(&self) -> &Ownership;
    fn ownership_mut(&mut self) -> &mut Ownership;
    /// Display name; may be empty.
    fn name(&self) -> &str;
    /// Set the creation and change times for a save at `now` over `stored`.
    fn stamp(&mut self, stored: Option<&Self>, now: DateTime<Utc>);

    fn builtin(&self) -> bool {
        false
    }

    fn integration(&self) -> Option<&str> {
        None
    }

    /// Comes from a file or a repository and cannot be changed here.
    fn readonly(&self) -> bool {
        false
    }

    /// Refuse an id that carrier keeps for itself. Only for a definition that
    /// is not stored yet: one that has such an id already stays usable.
    fn check_new_id(&self) -> Result<()> {
        Ok(())
    }

    /// Take over from `stored` what says where the definition comes from:
    /// which integration, pack or repository. Only carrier decides that, so it
    /// is applied to whatever anybody else saves. A new definition (`None`) has
    /// no origin. `written_back`: its repository already has the change, so
    /// the source it carries is the new one.
    fn keep_origin(&mut self, stored: Option<&Self>, written_back: bool) {
        let _ = (stored, written_back);
    }

    /// Every definition this one uses, each once.
    fn references(&self) -> Vec<Reference> {
        Vec::new()
    }

    /// Names of the operations that change something, which a `read` grant
    /// does not cover.
    fn writing_operations(&self) -> BTreeSet<String> {
        BTreeSet::new()
    }

    fn standing(&self) -> Standing<'_> {
        Standing {
            kind: Self::RESOURCE,
            ownership: self.ownership(),
            builtin: self.builtin(),
            integration: self.integration().filter(|i| !i.is_empty()),
        }
    }
}

/// Collects references, merging the operations of a source used twice.
#[derive(Default)]
struct References(Vec<Reference>);

impl References {
    fn add(&mut self, kind: ResourceKind, id: &str, operations: impl IntoIterator<Item = String>) {
        if id.is_empty() {
            return;
        }
        let at = self.0.iter().position(|r| r.kind == kind && r.id == id).unwrap_or_else(|| {
            self.0.push(Reference::new(kind, id));
            self.0.len() - 1
        });
        self.0[at].operations.extend(operations);
    }

    /// The fields a step, a nested part or an agent pool entry names other
    /// definitions with. They mean the same in every step type, so a new type
    /// that uses them is checked without being listed here.
    fn read(&mut self, fields: &Object) {
        let text = |name: &str| fields.get(name).and_then(Value::as_str).unwrap_or_default();
        self.add(ResourceKind::Agent, text("agent_id"), None);
        self.add(ResourceKind::Script, text("script_id"), None);
        self.add(ResourceKind::Workflow, text("workflow_id"), None);
        // `source` alone also names other things (a branch, a state key).
        if !text("operation").is_empty() {
            self.add(ResourceKind::DataSource, text("source"), Some(text("operation").to_owned()));
        }
        if let Some(runtime) = fields.get("runtime").and_then(Value::as_object) {
            let text = |name: &str| runtime.get(name).and_then(Value::as_str).unwrap_or_default();
            match text("kind") {
                "runner" => self.add(ResourceKind::Runner, text("runner_id"), None),
                "pool" => self.add(ResourceKind::Pool, text("pool_id"), None),
                _ => {}
            }
        }
        for addon in objects(fields, "addons") {
            let source = addon.get("source_id").and_then(Value::as_str).unwrap_or_default();
            let operations = addon.get("allowed_operations").and_then(Value::as_array).into_iter().flatten();
            self.add(ResourceKind::DataSource, source, operations.filter_map(Value::as_str).map(str::to_owned));
        }
        for nested in objects(fields, "parts").chain(objects(fields, "agent_pool")) {
            self.read(nested);
        }
    }
}

fn objects<'a>(fields: &'a Object, name: &str) -> impl Iterator<Item = &'a Object> {
    fields.get(name).and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_object)
}

/// The definitions `steps` use.
pub fn step_references<'a>(steps: impl IntoIterator<Item = &'a Step>) -> Vec<Reference> {
    let mut found = References::default();
    for step in steps {
        found.read(&step.config);
    }
    found.0
}

impl Owned for WorkflowDefinition {
    const RESOURCE: ResourceKind = ResourceKind::Workflow;

    fn ownership(&self) -> &Ownership {
        &self.ownership
    }

    fn ownership_mut(&mut self) -> &mut Ownership {
        &mut self.ownership
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn stamp(&mut self, stored: Option<&Self>, now: DateTime<Utc>) {
        self.created_at = stored.map_or(now, |s| s.created_at);
        self.updated_at = now;
        self.awaits_setup = false;
    }

    fn integration(&self) -> Option<&str> {
        self.integration.as_deref()
    }

    fn readonly(&self) -> bool {
        self.readonly
    }

    fn check_new_id(&self) -> Result<()> {
        if Self::is_chat_work_id(&self.id) {
            return Err(Error::Invalid(format!(
                "The id '{}' is reserved for the work people start in the chat; choose another",
                self.id
            )));
        }
        Ok(())
    }

    /// An integration's workflow stays one, and so visible to its
    /// administrators only, when its integration steps are edited out.
    fn keep_origin(&mut self, stored: Option<&Self>, written_back: bool) {
        self.managed_by = stored.and_then(|s| s.managed_by.clone());
        self.default_key = stored.and_then(|s| s.default_key.clone());
        self.pack_version = stored.and_then(|s| s.pack_version.clone());
        if !written_back {
            self.source = stored.and_then(|s| s.source.clone());
        }
        if let Some(integration) = stored.and_then(Owned::integration).filter(|i| !i.is_empty()) {
            self.integration = Some(integration.to_owned());
        }
    }

    fn references(&self) -> Vec<Reference> {
        step_references(self.steps.iter().chain(&self.on_finish))
    }
}

impl Owned for AgentDefinition {
    const RESOURCE: ResourceKind = ResourceKind::Agent;

    fn ownership(&self) -> &Ownership {
        &self.ownership
    }

    fn ownership_mut(&mut self) -> &mut Ownership {
        &mut self.ownership
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn stamp(&mut self, stored: Option<&Self>, now: DateTime<Utc>) {
        self.created_at = stored.map_or(Some(now), |s| s.created_at);
        self.updated_at = Some(now);
    }

    fn builtin(&self) -> bool {
        self.builtin && !self.is_configurable()
    }

    fn check_new_id(&self) -> Result<()> {
        if BUILTIN_AGENT_IDS.contains(&self.id.as_str()) {
            return Err(Error::Invalid(format!(
                "The id '{}' is reserved for an agent that comes with carrier; choose another",
                self.id
            )));
        }
        Ok(())
    }

    /// What an integration ships is up to its administrators, like its
    /// workflows, whoever is noted as the owner.
    fn integration(&self) -> Option<&str> {
        self.managed_by.as_deref()?.strip_prefix("integration:")
    }

    fn keep_origin(&mut self, stored: Option<&Self>, written_back: bool) {
        if let Some(stored) = stored.filter(|stored| stored.is_configurable()) {
            *self = stored.clone().with_settings_of(self);
            return;
        }
        self.managed_by = stored.and_then(|s| s.managed_by.clone());
        self.capabilities = stored.map(|s| s.capabilities).unwrap_or_default();
        if !written_back {
            self.source = stored.and_then(|s| s.source.clone());
        }
    }

    fn references(&self) -> Vec<Reference> {
        let mut found = References::default();
        for addon in &self.addons {
            if let AgentAddon::Datasource { source_id, allowed_operations, .. } = addon {
                found.add(ResourceKind::DataSource, source_id, allowed_operations.iter().cloned());
            }
        }
        // The members of a pool are not references: each joined by its owner's
        // choice.
        if self.default_runtime == RuntimeKind::Pool {
            found.add(ResourceKind::Pool, self.pool_id.as_deref().unwrap_or_default(), None);
        }
        found.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json;

    #[test]
    fn finds_what_steps_use_at_any_depth() {
        let steps: Vec<Step> = serde_json::from_value(json!([
            {"id": "a", "type": "claude-agent", "agent_id": "ag", "runtime": {"kind": "runner", "runner_id": "r"},
             "addons": [{"type": "datasource", "source_id": "ds", "allowed_operations": ["list"]}, {"type": "mcp"}]},
            {"id": "b", "type": "data_source", "source": "ds", "operation": "write"},
            {"id": "c", "type": "combined_datasource", "parts": [
                {"id": "p", "type": "combined_datasource", "parts": [{"type": "python", "script_id": "s"}]}]},
            {"id": "d", "type": "dynamic", "agent_pool": [{"agent_id": "ag2", "runtime": {"kind": "pool", "pool_id": "p"}}]},
            {"id": "e", "type": "workflow", "workflow_id": "w"},
            {"id": "f", "type": "other", "source": "ds2", "runtime": {"kind": "docker", "pool_id": "x"}},
        ]))
        .unwrap();
        let found = step_references(&steps);
        let flat: Vec<_> = found.iter().map(|r| (r.kind, r.id.as_str())).collect();
        use ResourceKind as K;
        assert_eq!(
            flat,
            [
                (K::Agent, "ag"),
                (K::Runner, "r"),
                (K::DataSource, "ds"),
                (K::Script, "s"),
                (K::Agent, "ag2"),
                (K::Pool, "p"),
                (K::Workflow, "w"),
            ]
        );
        assert_eq!(found[2].operations, ["list", "write"].map(str::to_owned).into());
    }

    #[test]
    fn the_ids_of_chat_work_are_reserved() {
        let refusal = |id: &str| {
            serde_json::from_value::<WorkflowDefinition>(json!({ "id": id })).unwrap().check_new_id().is_err()
        };
        assert!(["chat-work", "chat-work-0011223344556677", "Chat-Work-x"].into_iter().all(refusal));
        assert!(!["chat-workshop", "my-chat-work", "chat", ""].into_iter().any(refusal));
    }

    #[test]
    fn an_agent_uses_its_pool_only_when_it_runs_there() {
        let agent = |runtime: &str| -> AgentDefinition {
            serde_json::from_value(json!({"id": "a", "default_runtime": runtime, "pool_id": "p"})).unwrap()
        };
        assert_eq!(agent("pool").references(), [Reference::new(ResourceKind::Pool, "p")]);
        assert!(agent("local").references().is_empty());
    }
}
