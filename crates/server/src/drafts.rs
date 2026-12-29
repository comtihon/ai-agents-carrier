//! Changes of workflows that are not live yet: what the chat makes, until its
//! user publishes it.
//!
//! A draft belongs to one person and one workflow. The live definition stays
//! as it is, and is checked again when the draft takes its place.

use std::collections::BTreeMap;
use std::sync::Arc;

use carrier_auth::approvals::check_naming;
use carrier_auth::visibility::can_edit;
use carrier_core::model::{Caller, Document, Owned, WorkflowDefinition};
use carrier_core::ports::Repository;
use carrier_core::{json, Error, Object, Result, Value};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// What a draft can hold: what `/workflows` takes.
const FIELDS: [&str; 15] = [
    "name",
    "description",
    "steps",
    "on_finish",
    "ui",
    "use_storage",
    "enabled",
    "use_meta_llm",
    "fail_on_quota",
    "max_concurrency",
    "brain_access",
    "brain_write_prefixes",
    "approvers",
    "visibility",
    "team_id",
];
/// Only a wish of whoever publishes a draft.
const SCOPE: [&str; 2] = ["visibility", "team_id"];
const MAX_NOTES: usize = 50;
const MAX_RACES: usize = 20;

/// Whose private things something is among.
pub(crate) fn owner_key(caller: &Caller) -> String {
    match caller {
        Caller::System => "system".into(),
        Caller::ApiKey { .. } => "api-key".into(),
        Caller::User { subject, .. } => format!("user:{}", subject.id),
    }
}

/// A short message about a change, shown on the canvas.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Note {
    pub revision: u64,
    pub text: String,
    pub at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Draft {
    pub id: String,
    owner: String,
    pub workflow_id: String,
    /// There is no such workflow yet.
    pub is_new: bool,
    /// Which live version it began from.
    pub base_updated_at: Option<DateTime<Utc>>,
    /// The whole definition, as `PUT /workflows/{id}` takes it.
    pub definition: Object,
    pub notes: Vec<Note>,
    /// Raised by every change.
    pub revision: u64,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl Document for Draft {
    const COLLECTION: &'static str = "workflow_drafts";
    const KIND: &'static str = "workflow draft";

    fn id(&self) -> &str {
        &self.id
    }
}

/// The part of a workflow that a draft holds.
pub fn definition_of(workflow: &WorkflowDefinition) -> Result<Object> {
    let Value::Object(mut fields) = serde_json::to_value(workflow).map_err(Error::internal)? else {
        return Err(Error::internal("a workflow is no JSON object"));
    };
    fields.retain(|name, _| FIELDS.contains(&name.as_str()) && !SCOPE.contains(&name.as_str()));
    Ok(fields)
}

impl Draft {
    /// The workflow it would make of `live`.
    pub fn applied(&self, live: Option<&WorkflowDefinition>) -> Result<WorkflowDefinition> {
        let mut whole = match live {
            Some(live) => serde_json::to_value(live).map_err(Error::internal)?,
            None => json!({ "id": self.workflow_id }),
        };
        if let Value::Object(whole) = &mut whole {
            let fields = self.definition.iter().filter(|(name, _)| !SCOPE.contains(&name.as_str()));
            whole.extend(fields.map(|(name, value)| (name.clone(), value.clone())));
        }
        serde_path_to_error::deserialize(whole)
            .map_err(|error| Error::Invalid(format!("{}: {}", error.path(), error.inner())))
    }

    /// Whether somebody changed or deleted the live workflow since.
    pub fn is_outdated(&self, live: Option<&WorkflowDefinition>) -> bool {
        self.base_updated_at != live.map(|live| live.updated_at)
    }
}

/// Refuse a change of a workflow that the caller could not publish.
pub fn check_editable(caller: &Caller, live: Option<&WorkflowDefinition>) -> Result<()> {
    match live {
        Some(live) if live.readonly => Err(Error::Forbidden(format!("Workflow '{}' is read-only", live.id))),
        Some(live) if !can_edit(caller, live.standing()) => {
            Err(Error::Forbidden(format!("You may not change workflow '{}'", live.id)))
        }
        _ => Ok(()),
    }
}

/// What differs between two definitions, for people who watch.
pub fn changes(before: &Object, after: &Object) -> Vec<Value> {
    let mut found = Vec::new();
    for field in ["steps", "on_finish"] {
        let steps = |of: &Object| -> BTreeMap<String, Value> {
            let steps = of.get(field).and_then(Value::as_array).into_iter().flatten();
            steps.filter_map(|step| Some((step["id"].as_str()?.to_owned(), step.clone()))).collect()
        };
        let (old, new) = (steps(before), steps(after));
        let order = after.get(field).and_then(Value::as_array).into_iter().flatten();
        for id in order.filter_map(|step| step["id"].as_str()) {
            let change = match old.get(id) {
                None => "added",
                Some(step) if new.get(id) != Some(step) => "changed",
                Some(_) => continue,
            };
            found.push(json!({ "in": field, "step_id": id, "change": change }));
        }
        let gone = old.keys().filter(|id| !new.contains_key(*id));
        found.extend(gone.map(|id| json!({ "in": field, "step_id": id, "change": "removed" })));
    }
    let settings = FIELDS.iter().filter(|name| !["steps", "on_finish", "ui"].contains(name));
    let changed = settings.filter(|name| before.get(**name) != after.get(**name));
    found.extend(changed.map(|name| json!({ "in": "settings", "field": name, "change": "changed" })));
    found
}

/// The drafts of everybody.
#[derive(Clone)]
pub struct Drafts(Arc<dyn Repository<Draft>>);

fn missing(workflow_id: &str) -> Error {
    Error::NotFound(format!("There is no draft of workflow '{workflow_id}'"))
}

impl Drafts {
    pub fn new(drafts: Arc<dyn Repository<Draft>>) -> Self {
        Self(drafts)
    }

    fn id(caller: &Caller, workflow_id: &str) -> String {
        format!("{}|{workflow_id}", owner_key(caller))
    }

    /// The caller's own, the latest first.
    pub async fn of(&self, caller: &Caller) -> Result<Vec<Draft>> {
        let mut drafts = self.0.find(Object::from_iter([("owner".to_owned(), json!(owner_key(caller)))])).await?;
        drafts.sort_by_key(|draft| std::cmp::Reverse(draft.updated_at));
        Ok(drafts)
    }

    pub async fn find(&self, caller: &Caller, workflow_id: &str) -> Result<Option<Draft>> {
        self.0.get(&Self::id(caller, workflow_id)).await
    }

    pub async fn get(&self, caller: &Caller, workflow_id: &str) -> Result<Draft> {
        self.find(caller, workflow_id).await?.ok_or_else(|| missing(workflow_id))
    }

    /// Set the fields in `definition`; the others stay as they are in the
    /// draft, else in `live`. With `revision` only while the draft has that
    /// one (0: there is none yet).
    pub async fn save(
        &self,
        caller: &Caller,
        workflow_id: &str,
        definition: &Object,
        live: Option<&WorkflowDefinition>,
        revision: Option<u64>,
    ) -> Result<Draft> {
        if let Some(name) = definition.keys().find(|name| !FIELDS.contains(&name.as_str())) {
            return Err(Error::Invalid(format!("A workflow has no field '{name}' that can be changed")));
        }
        let id = Self::id(caller, workflow_id);
        for _ in 0..MAX_RACES {
            let found = self.0.get_versioned(&id).await?;
            let current = found.as_ref().map_or(0, |found| found.item.revision);
            if revision.is_some_and(|revision| revision != current) {
                return Err(Error::Conflict(format!(
                    "The draft of workflow '{workflow_id}' has changed meanwhile; read it again"
                )));
            }
            let now = Utc::now();
            let (mut draft, version) = match found {
                Some(found) => (found.item, Some(found.version)),
                None => {
                    let draft = Draft {
                        id: id.clone(),
                        owner: owner_key(caller),
                        workflow_id: workflow_id.to_owned(),
                        is_new: live.is_none(),
                        base_updated_at: live.map(|live| live.updated_at),
                        definition: live.map(definition_of).transpose()?.unwrap_or_default(),
                        notes: Vec::new(),
                        revision: 0,
                        created_at: now,
                        updated_at: now,
                    };
                    (draft, None)
                }
            };
            draft.definition.extend(definition.iter().map(|(name, value)| (name.clone(), value.clone())));
            // What cannot be read cannot be drawn either.
            let whole = draft.applied(live)?;
            if let Some(live) = live {
                check_naming(caller, &live.all_approvers(), &whole.all_approvers())?;
            }
            draft.revision += 1;
            draft.updated_at = now;
            let written = match version {
                Some(version) => self.0.replace_version(&draft, &version).await?,
                None => match self.0.insert(&draft).await {
                    Err(Error::Conflict(_)) => false,
                    result => result.map(|()| true)?,
                },
            };
            if written {
                return Ok(draft);
            }
        }
        Err(Error::Conflict(format!("The draft of workflow '{workflow_id}' is being changed elsewhere; try again")))
    }

    /// Say something about the last change.
    pub async fn note(&self, draft: &Draft, text: String) -> Result<()> {
        for _ in 0..MAX_RACES {
            let Some(mut found) = self.0.get_versioned(&draft.id).await? else { return Ok(()) };
            let notes = &mut found.item.notes;
            notes.push(Note { revision: draft.revision, text: text.clone(), at: Utc::now() });
            let excess = notes.len().saturating_sub(MAX_NOTES);
            notes.drain(..excess);
            if self.0.replace_version(&found.item, &found.version).await? {
                return Ok(());
            }
        }
        Err(Error::Conflict("the draft is being changed by others".into()))
    }

    pub async fn delete(&self, caller: &Caller, workflow_id: &str) -> Result<()> {
        if self.0.delete(&Self::id(caller, workflow_id)).await? {
            Ok(())
        } else {
            Err(missing(workflow_id))
        }
    }

    /// All of a user who is no more.
    pub async fn forget(&self, sub: &str) -> Result<()> {
        for draft in self.0.find(Object::from_iter([("owner".to_owned(), json!(format!("user:{sub}")))])).await? {
            self.0.delete(&draft.id).await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn changes_name_the_steps_and_settings() {
        let of = |value: Value| value.as_object().unwrap().clone();
        let before = of(json!({ "name": "A", "steps": [{ "id": "a", "x": 1 }, { "id": "b" }, { "id": "c" }] }));
        let after =
            of(json!({ "name": "B", "steps": [{ "id": "d" }, { "id": "a", "x": 2 }, { "id": "c" }], "ui": {} }));
        let expected = [
            json!({ "in": "steps", "step_id": "d", "change": "added" }),
            json!({ "in": "steps", "step_id": "a", "change": "changed" }),
            json!({ "in": "steps", "step_id": "b", "change": "removed" }),
            json!({ "in": "settings", "field": "name", "change": "changed" }),
        ];
        assert_eq!(changes(&before, &after), expected);
        assert!(changes(&after, &after).is_empty());
    }
}
