//! How a run is stored, shared by both databases.

use std::collections::BTreeMap;
use std::time::Duration;

use carrier_core::model::{Run, RunStatus};
use carrier_core::{Error, Object, Result, Value};
use carrier_net::mask::masker;
use chrono::{DateTime, Utc};
use mongodb::bson::{doc, Bson, Document};

use crate::codec::{encode, from_document, with_id, Unrepresentable};

/// Written only by the lease operations.
pub(crate) const OWNERSHIP: [&str; 4] = ["owner_id", "epoch", "lease_expires_at", "heartbeat_at"];
/// Written only by `add_workspace` and `remove_workspaces`.
pub(crate) const WORKSPACES: &str = "runner_workspaces";
/// Where the weight of a run sits; a [`carrier_core::ports::RunSummary`] has
/// none of them.
pub(crate) const HEAVY: [&str; 6] = ["state", "step_inputs", "step_outputs", "routing_log", "trace_data", "dynamic"];
/// A running run without any lease (its process died between setting it
/// running and claiming it) counts as abandoned once not written for this long,
/// unless the store was told otherwise.
pub(crate) const UNOWNED_GRACE: Duration = Duration::from_secs(60);

/// An unowned running run last written before this moment is abandoned.
pub(crate) fn unowned_before(now: DateTime<Utc>, grace: Duration) -> DateTime<Utc> {
    let grace = chrono::Duration::from_std(grace).ok();
    grace.and_then(|grace| now.checked_sub_signed(grace)).unwrap_or(DateTime::<Utc>::MIN_UTC)
}

/// The final status a run may be ended with.
pub(crate) fn check_final(id: &str, status: RunStatus) -> Result<()> {
    if status.is_terminal() {
        return Ok(());
    }
    Err(Error::Invalid(format!("run '{id}' cannot be ended as {status:?}: that is not a final status")))
}

/// State entries are looked up by scalars only; anything else has no single
/// meaning of "equal".
pub(crate) fn check_scalar(key: &str, value: &Value) -> Result<()> {
    if value.is_object() || value.is_array() {
        return Err(Error::Invalid(format!("runs cannot be found by state '{key}': the value is not a scalar")));
    }
    Ok(())
}

/// Keys lose NUL characters when they are stored.
pub(crate) fn stored_key(key: &str) -> String {
    key.replace('\0', "")
}

/// The document of `run`. Secret values carrier holds are masked, since this is
/// what the API hands out, except in the definition snapshot: resuming builds
/// the graph from it.
pub(crate) fn to_document(run: &Run) -> Result<Document> {
    let mut run = run.clone();
    let definition = run.workflow_definition.take();
    let masker = masker();
    run.user_request = mask_text(run.user_request);
    for object in [&mut run.state, &mut run.step_inputs, &mut run.step_outputs, &mut run.trace_data, &mut run.dynamic] {
        *object = mask_object(std::mem::take(object));
    }
    run.routing_log = std::mem::take(&mut run.routing_log).into_iter().map(|v| masker.mask_known(v)).collect();
    if let Some(pause) = &mut run.pause {
        pause.message = mask_text(std::mem::take(&mut pause.message));
    }
    run.workflow_definition = definition;
    match encode(&run, Unrepresentable::Approximate) {
        Ok(Bson::Document(fields)) => Ok(with_id(&run.id, fields)),
        Ok(_) => Err(Error::Internal(format!("run '{}' is not an object", run.id))),
        Err(e) => Err(Error::Invalid(format!("run '{}' cannot be stored: {e}", run.id))),
    }
}

pub(crate) fn mask_object(object: Object) -> Object {
    match masker().mask_known(Value::Object(object)) {
        Value::Object(object) => object,
        _ => Object::new(),
    }
}

pub(crate) fn mask_text(text: String) -> String {
    match masker().mask_known(Value::String(text)) {
        Value::String(text) => text,
        _ => String::new(),
    }
}

pub(crate) fn to_run(document: Document) -> Result<Run> {
    let id = document.get_str("_id").unwrap_or_default().to_owned();
    from_document(document).map_err(|e| Error::Internal(format!("stored run '{id}' cannot be read: {e}")))
}

/// Leaves out runs that cannot be read, so that one does not hide the others.
pub(crate) fn to_runs(documents: impl IntoIterator<Item = Document>) -> Vec<Run> {
    let runs = documents.into_iter().map(to_run);
    runs.filter_map(|run| run.inspect_err(|e| tracing::error!("{e}")).ok()).collect()
}

/// The stored form of the fields given to `RunStore::patch`, by path.
///
/// Whole fields are read into the model first, which finds misspelt names and
/// wrong types and tells dates from text. Paths into a field are taken as they
/// are, except that `pause` and `waiting_transition` hold dates.
pub(crate) fn patch_fields(run_id: &str, fields: Object) -> Result<BTreeMap<String, Bson>> {
    let invalid = |detail: String| Error::Invalid(format!("run '{run_id}' cannot be changed: {detail}"));
    let mut patch = BTreeMap::new();
    let mut whole = doc! {"_id": run_id, "graph_id": "", "status": "running"};
    let mut names = Vec::new();
    for (path, value) in fields {
        let segments: Vec<_> = path.split('.').collect();
        let root = segments[0];
        if segments.iter().any(|s| s.is_empty() || s.starts_with('$')) {
            return Err(invalid(format!("'{path}' is not a field path")));
        }
        if ["id", "_id", WORKSPACES].contains(&root) || OWNERSHIP.contains(&root) {
            return Err(invalid(format!("'{root}' has its own operations")));
        }
        let value = if root == "workflow_definition" { value } else { masker().mask_known(value) };
        if segments.len() == 1 {
            whole.insert(&path, encode(&value, Unrepresentable::Approximate)?);
            names.push(path);
        } else {
            let has_dates = matches!(root, "pause" | "waiting_transition");
            let date = value.as_str().filter(|_| has_dates).and_then(crate::codec::parse_date);
            patch.insert(path, date.map_or_else(|| encode(&value, Unrepresentable::Approximate), Ok)?);
        }
    }
    let run: Run = from_document(whole).map_err(|e| invalid(e.to_string()))?;
    let Bson::Document(mut whole) = encode(&run, Unrepresentable::Approximate)? else {
        return Err(invalid("not an object".into()));
    };
    for name in names {
        let value = whole.remove(&name).ok_or_else(|| invalid(format!("there is no field '{name}'")))?;
        patch.insert(name, value);
    }
    Ok(patch)
}

/// The conflict of a write at an outdated epoch.
pub(crate) fn stale(run: &Run, stored_epoch: u64) -> Error {
    Error::Conflict(format!(
        "run '{}': write refused, loaded at epoch {} but the run is at epoch {stored_epoch}",
        run.id, run.epoch
    ))
}

/// The conflict of a second run for the same trigger message or commit.
pub(crate) fn duplicate(run: &Run, key: &str) -> Error {
    let subject = if run.trigger_message_id.as_deref() == Some(key) { "message " } else { "" };
    Error::Conflict(format!("workflow '{}' already has a run for {subject}{key}", run.graph_id))
}

pub(crate) fn exists(id: &str) -> Error {
    Error::Conflict(format!("run '{id}' already exists"))
}

pub(crate) fn missing(id: &str) -> Error {
    Error::not_found("run", id)
}

#[cfg(test)]
mod tests {
    use carrier_core::json;
    use carrier_core::model::RunPause;

    use super::*;

    fn object(value: Value) -> Object {
        value.as_object().unwrap().clone()
    }

    #[test]
    fn masks_known_secrets_but_not_the_definition() {
        masker().add("store-test-secret-value");
        let secret = json!({"x": "a store-test-secret-value b", "at": "2026-01-01T00:00:00Z"});
        let mut run = Run::new("r", "w", "use store-test-secret-value");
        run.state = object(secret.clone());
        run.step_outputs = object(secret.clone());
        run.workflow_definition = Some(secret.clone());
        let stored = to_run(to_document(&run).unwrap()).unwrap();
        assert_eq!(stored.user_request, "use ****");
        assert_eq!(stored.state["x"], "a **** b");
        assert_eq!(stored.step_outputs, stored.state);
        assert_eq!(stored.workflow_definition, Some(secret));
        let patch = patch_fields("r", object(json!({"state.y": "store-test-secret-value"}))).unwrap();
        assert_eq!(patch["state.y"], Bson::from("****"));
    }

    #[test]
    fn patches_have_the_types_of_the_model() {
        let date = "2026-01-01T00:00:00Z";
        let pause = RunPause {
            reason: "usage_limit".into(),
            step_id: "s".into(),
            key: None,
            job_ids: vec![],
            agent_id: None,
            message: String::new(),
            resets_at: None,
            resume_at: date.parse().unwrap(),
            since: date.parse().unwrap(),
            waits: 1,
        };
        let patch = patch_fields(
            "r",
            object(json!({
                "updated_at": date, "pause": pause, "status": RunStatus::Failed, "agent_url": null,
                "state.note": date, "waiting_transition.started_at": date, "recovery_attempts": 0,
            })),
        )
        .unwrap();
        let is_date = |value: &Bson| matches!(value, Bson::DateTime(_));
        assert!(is_date(&patch["updated_at"]) && is_date(&patch["waiting_transition.started_at"]));
        assert!(is_date(&patch["pause"].as_document().unwrap()["resume_at"]));
        assert_eq!(patch["state.note"], Bson::from(date));
        assert_eq!((&patch["status"], &patch["agent_url"]), (&Bson::from("failed"), &Bson::Null));
        assert_eq!(patch.len(), 7);
    }

    #[test]
    fn refuses_patches_that_would_break_a_run() {
        for (fields, message) in [
            (json!({"epoch": 3}), "'epoch' has its own operations"),
            (json!({"lease_expires_at": null}), "has its own operations"),
            (json!({"runner_workspaces.0.dir": "x"}), "has its own operations"),
            (json!({"stauts": "failed"}), "no field 'stauts'"),
            (json!({"status": "done"}), "unknown variant `done`"),
            (json!({"state.$set": 1}), "not a field path"),
            (json!({"state..x": 1}), "not a field path"),
        ] {
            let error = patch_fields("r", object(fields)).unwrap_err().to_string();
            assert!(error.contains(message), "{error}");
        }
    }
}
