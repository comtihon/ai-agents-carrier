//! What one writer changed in a run, so that only that is written.
//!
//! Other writers change other parts of the same document at the same time; see
//! [`carrier_core::ports::RunStore`] for who owns what.

use std::collections::{BTreeMap, BTreeSet};

use carrier_core::model::Run;
use carrier_core::{Object, Result, Value};
use mongodb::bson::{doc, Bson, Document};
use mongodb::options::UpdateModifications;
use serde::Serialize;

use crate::codec::{encode, Unrepresentable};
use crate::run_document::{mask_object, mask_text, stored_key};

/// Changed entries of one object field, such as `state`. Names are literal.
#[derive(Debug, Default, PartialEq)]
struct Entries {
    set: Vec<(String, Bson)>,
    unset: Vec<String>,
    /// New items at the end of a list.
    append: Vec<(String, Vec<Bson>)>,
}

/// The difference between two versions of a run.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct Changes {
    fields: Document,
    entries: BTreeMap<&'static str, Entries>,
    journal: Vec<Bson>,
}

const JOURNAL: &str = "routing_log";

fn stored<T: Serialize + ?Sized>(value: &T) -> Result<Bson> {
    encode(value, Unrepresentable::Approximate)
}

/// `value` under `key` as it is stored: masked, without what BSON cannot hold.
fn stored_entry(key: &str, value: &Value) -> Result<Option<(String, Bson)>> {
    let masked = mask_object(Object::from_iter([(key.to_owned(), value.clone())]));
    masked.into_iter().next().map(|(key, value)| Ok((stored_key(&key), stored(&value)?))).transpose()
}

fn stored_items(items: &[Value]) -> Result<Vec<Bson>> {
    items.iter().map(|item| Ok(stored_entry("item", item)?.map_or(Bson::Null, |(_, item)| item))).collect()
}

/// What `after` has beyond `before`, if it only grew at its end.
fn grown<'a>(before: &[Value], after: &'a [Value]) -> Option<&'a [Value]> {
    after.strip_prefix(before).filter(|new| !new.is_empty())
}

/// Whether `$set` and `$unset` can address an entry called `name`.
fn is_plain(name: &str) -> bool {
    !name.is_empty() && !name.contains('.') && !name.starts_with('$')
}

impl Changes {
    /// What has to be written to turn `before`, as it was read, into `after`.
    /// Ownership and `runner_workspaces` have operations of their own and are
    /// left out, as are `id` and `updated_at`.
    pub(crate) fn between(before: &Run, after: &Run) -> Result<Self> {
        // Without `..`, so that a new field cannot be forgotten.
        let Run {
            id: _,
            graph_id,
            user_request,
            status,
            parent_run_id,
            started_by,
            kind,
            agent_url,
            workflow_definition,
            state,
            runner_workspaces: _,
            current_step,
            step_statuses,
            step_inputs,
            step_outputs,
            waiting_transition,
            pause,
            routing_log,
            dynamic,
            langsmith_run_id,
            trace_data,
            recovery_attempts,
            last_recovery_at,
            trigger_message_id,
            pr_head_dedup_key,
            owner_id: _,
            epoch: _,
            lease_expires_at: _,
            heartbeat_at: _,
            created_at,
            updated_at: _,
        } = after;
        let mut changes = Self::default();
        changes.field("graph_id", &before.graph_id, graph_id)?;
        changes.field("status", &before.status, status)?;
        changes.field("parent_run_id", &before.parent_run_id, parent_run_id)?;
        changes.field("started_by", &before.started_by, started_by)?;
        changes.field("kind", &before.kind, kind)?;
        changes.field("agent_url", &before.agent_url, agent_url)?;
        changes.field("workflow_definition", &before.workflow_definition, workflow_definition)?;
        changes.field("current_step", &before.current_step, current_step)?;
        changes.field("waiting_transition", &before.waiting_transition, waiting_transition)?;
        changes.field("langsmith_run_id", &before.langsmith_run_id, langsmith_run_id)?;
        changes.field("recovery_attempts", &before.recovery_attempts, recovery_attempts)?;
        changes.field("last_recovery_at", &before.last_recovery_at, last_recovery_at)?;
        changes.field("trigger_message_id", &before.trigger_message_id, trigger_message_id)?;
        changes.field("pr_head_dedup_key", &before.pr_head_dedup_key, pr_head_dedup_key)?;
        changes.field("created_at", &before.created_at, created_at)?;
        if before.user_request != *user_request {
            changes.field("user_request", &before.user_request, &mask_text(user_request.clone()))?;
        }
        if before.pause != *pause {
            let mut pause = pause.clone();
            if let Some(pause) = &mut pause {
                pause.message = mask_text(std::mem::take(&mut pause.message));
            }
            changes.field("pause", &before.pause, &pause)?;
        }

        let statuses = changes.entries.entry("step_statuses").or_default();
        for (step, status) in step_statuses.iter().filter(|(step, s)| before.step_statuses.get(*step) != Some(*s)) {
            statuses.set.push((stored_key(step), stored(status)?));
        }
        statuses.unset = before.step_statuses.keys().filter(|s| !step_statuses.contains_key(*s)).cloned().collect();

        changes.object("state", &before.state, state, false)?;
        changes.object("step_inputs", &before.step_inputs, step_inputs, false)?;
        changes.object("step_outputs", &before.step_outputs, step_outputs, false)?;
        changes.object("dynamic", &before.dynamic, dynamic, false)?;
        changes.object("trace_data", &before.trace_data, trace_data, true)?;
        match grown(&before.routing_log, routing_log) {
            Some(new) => changes.journal = stored_items(new)?,
            None if before.routing_log == *routing_log => {}
            None => {
                changes.fields.insert(JOURNAL, stored_items(routing_log)?);
            }
        }
        changes.entries.retain(|_, entries| *entries != Entries::default());
        Ok(changes)
    }

    /// Remove `keys` from the state.
    pub(crate) fn unset_state(keys: &[String]) -> Self {
        let unset = keys.iter().map(|key| stored_key(key)).collect::<BTreeSet<_>>().into_iter().collect();
        let entries = BTreeMap::from([("state", Entries { unset, ..Entries::default() })]);
        Self { entries, ..Self::default() }
    }

    /// Also write this field, whatever it was.
    pub(crate) fn with(mut self, name: &str, value: impl Into<Bson>) -> Self {
        self.fields.insert(name, value);
        self
    }

    fn field<T: Serialize + PartialEq>(&mut self, name: &str, before: &T, after: &T) -> Result<()> {
        if before != after {
            self.fields.insert(name, stored(after)?);
        }
        Ok(())
    }

    /// `lists_grow`: lists in it are journals of a single writer.
    fn object(&mut self, name: &'static str, before: &Object, after: &Object, lists_grow: bool) -> Result<()> {
        let mut entries = Entries::default();
        let mut kept = BTreeSet::new();
        for (key, value) in after {
            let old = before.get(key);
            if old == Some(value) {
                kept.insert(key.clone());
                continue;
            }
            if let (true, Some(Value::Array(old)), Value::Array(new)) = (lists_grow, old, value) {
                if let Some(new) = grown(old, new) {
                    entries.append.push((key.clone(), stored_items(new)?));
                    kept.insert(key.clone());
                    continue;
                }
            }
            let Some((key, value)) = stored_entry(key, value)? else { continue };
            // A masked secret or a rounded number differs from what is stored
            // only until it is encoded.
            let same = match before.get(&key) {
                Some(old) => stored(old)? == value,
                None => false,
            };
            kept.insert(key.clone());
            if !same {
                entries.set.retain(|(k, _)| *k != key);
                entries.set.push((key, value));
            }
        }
        entries.unset = before.keys().filter(|key| !kept.contains(*key)).cloned().collect();
        self.entries.insert(name, entries);
        Ok(())
    }

    /// The update that applies the changes in one step.
    pub(crate) fn into_update(self) -> UpdateModifications {
        let names = |e: &Entries| {
            let written = e.set.iter().map(|(name, _)| name).chain(e.append.iter().map(|(name, _)| name));
            written.chain(&e.unset).all(|name| is_plain(name))
        };
        let nothing = self.fields.is_empty() && self.journal.is_empty() && self.entries.values().all(Entries::is_empty);
        if !nothing && self.entries.values().all(names) {
            self.into_operators().into()
        } else {
            vec![self.into_stage()].into()
        }
    }

    fn into_operators(self) -> Document {
        let (mut set, mut unset, mut push) = (self.fields, Document::new(), Document::new());
        if !self.journal.is_empty() {
            push.insert(JOURNAL, doc! {"$each": self.journal});
        }
        for (field, entries) in self.entries {
            set.extend(entries.set.into_iter().map(|(name, value)| (format!("{field}.{name}"), value)));
            unset.extend(entries.unset.into_iter().map(|name| (format!("{field}.{name}"), Bson::from(""))));
            let appended = entries.append.into_iter();
            push.extend(appended.map(|(name, items)| (format!("{field}.{name}"), doc! {"$each": items}.into())));
        }
        let operators = [("$set", set), ("$unset", unset), ("$push", push)];
        operators.into_iter().filter(|(_, d)| !d.is_empty()).map(|(name, d)| (name.to_owned(), d.into())).collect()
    }

    /// The same as a pipeline stage. Operators would read a dot in a name as a
    /// path; here names are data.
    fn into_stage(self) -> Document {
        let literal = |value: Bson| doc! {"$literal": value};
        let list =
            |input: Bson, new: Vec<Bson>| doc! {"$concatArrays": [{"$ifNull": [input, []]}, literal(new.into())]};
        let mut set: Document = self.fields.into_iter().map(|(name, value)| (name, literal(value).into())).collect();
        if !self.journal.is_empty() {
            set.insert(JOURNAL, list(format!("${JOURNAL}").into(), self.journal));
        }
        for (field, entries) in self.entries {
            let current = doc! {"$ifNull": [format!("${field}"), {}]};
            let mut replaced = entries.unset;
            let mut written: Vec<Bson> = Vec::new();
            for (name, value) in entries.set {
                written.push(doc! {"k": literal(name.clone().into()), "v": literal(value)}.into());
                replaced.push(name);
            }
            for (name, items) in entries.append {
                let old = doc! {"$getField": {"field": literal(name.clone().into()), "input": current.clone()}};
                written.push(doc! {"k": literal(name.clone().into()), "v": list(old.into(), items)}.into());
                replaced.push(name);
            }
            let is_replaced = doc! {"$in": ["$$entry.k", literal(replaced.into())]};
            let entries = doc! {"$objectToArray": current};
            let left = doc! {"$filter": {"input": entries, "as": "entry", "cond": {"$not": [is_replaced]}}};
            set.insert(field, doc! {"$arrayToObject": {"$concatArrays": [left, written]}});
        }
        doc! {"$set": set}
    }

    /// The same on a document in memory.
    pub(crate) fn apply(self, document: &mut Document) {
        fn append(list: &mut Bson, items: Vec<Bson>) {
            match list {
                Bson::Array(list) => list.extend(items),
                other => *other = items.into(),
            }
        }
        document.extend(self.fields);
        if !self.journal.is_empty() {
            append(document.entry(JOURNAL.to_owned()).or_insert(Bson::Null), self.journal);
        }
        for (field, entries) in self.entries {
            let object = document.entry(field.to_owned()).or_insert(Bson::Null);
            let mut fields = match std::mem::replace(object, Bson::Null) {
                Bson::Document(fields) => fields,
                _ => Document::new(),
            };
            for name in &entries.unset {
                fields.remove(name);
            }
            fields.extend(entries.set);
            for (name, items) in entries.append {
                append(fields.entry(name).or_insert(Bson::Null), items);
            }
            *object = fields.into();
        }
    }
}

impl Entries {
    fn is_empty(&self) -> bool {
        self.set.is_empty() && self.unset.is_empty() && self.append.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use carrier_core::json;
    use carrier_net::mask::masker;

    use super::*;
    use crate::run_document::{to_document, to_run};

    fn object(value: Value) -> Object {
        value.as_object().unwrap().clone()
    }

    fn run() -> Run {
        let mut run = Run::new("r", "w", "go");
        run.state = object(json!({"big": "x".repeat(1000), "n": 1, "gone": 1, "_agent_progress_a": ["one"]}));
        run.routing_log = vec![json!({"node": "a"})];
        run.trace_data = object(json!({"llm_calls": [1], "dropped": 0}));
        to_run(to_document(&run).unwrap()).unwrap()
    }

    fn operators(before: &Run, after: &Run) -> Document {
        match Changes::between(before, after).unwrap().into_update() {
            UpdateModifications::Document(update) => update,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn only_what_changed_is_written() {
        let before = run();
        assert_eq!(Changes::between(&before, &before).unwrap(), Changes::default());
        let mut after = before.clone();
        after.state.insert("n".into(), json!(2));
        after.state.shift_remove("gone");
        after.routing_log.push(json!({"node": "b"}));
        after.trace_data = object(json!({"llm_calls": [1, 2], "dropped": 1}));
        after.current_step = Some("b".into());
        let expected = doc! {
            "$set": {"current_step": "b", "state.n": 2, "trace_data.dropped": 1},
            "$unset": {"state.gone": ""},
            "$push": {"routing_log": {"$each": [{"node": "b"}]}, "trace_data.llm_calls": {"$each": [2]}},
        };
        assert_eq!(operators(&before, &after), expected);
    }

    /// The checkpoint holds the original, the document what may be shown: that
    /// is no difference, or every commit would write it again.
    #[test]
    fn what_storage_altered_is_not_written_again() {
        masker().add("changes-test-secret-value");
        let mut original = run();
        original.state = object(json!({"secret": "a changes-test-secret-value", "huge": u64::MAX, "nul\0": 1}));
        let before = to_run(to_document(&original).unwrap()).unwrap();
        assert_ne!(before.state, original.state);
        assert_eq!(Changes::between(&before, &original).unwrap(), Changes::default());
        original.state.insert("secret".into(), "b changes-test-secret-value".into());
        assert_eq!(operators(&before, &original), doc! {"$set": {"state.secret": "b ****"}});
    }

    #[test]
    fn every_field_of_the_model_is_compared() {
        let before = to_document(&run()).unwrap();
        let own = ["_id", "updated_at", "owner_id", "epoch", "lease_expires_at", "heartbeat_at", "runner_workspaces"];
        for name in before.keys().filter(|name| !own.contains(&name.as_str())) {
            let mut changed = before.clone();
            let date = Bson::DateTime(mongodb::bson::DateTime::from_millis(1_760_000_000_000));
            let value: Bson = match name.as_str() {
                "status" => "failed".into(),
                "kind" => "job".into(),
                "step_statuses" => doc! {"a": "failed"}.into(),
                "recovery_attempts" => 7.into(),
                "created_at" | "last_recovery_at" => date,
                "waiting_transition" => {
                    doc! {"source": "a", "target": "b", "wait_seconds": 1.0, "started_at": date}.into()
                }
                "pause" => doc! {"reason": "r", "step_id": "a", "resume_at": date.clone(), "since": date}.into(),
                "routing_log" => vec![Bson::from("x")].into(),
                "state" | "step_inputs" | "step_outputs" | "dynamic" | "trace_data" => doc! {"x": 1}.into(),
                _ => "other".into(),
            };
            changed.insert(name, value);
            let (old, new) = (to_run(before.clone()).unwrap(), to_run(changed).unwrap());
            let mut written = before.clone();
            Changes::between(&old, &new).unwrap().apply(&mut written);
            assert_eq!(to_run(written).unwrap(), new, "{name}");
            assert_ne!(old, new, "{name}");
        }
    }
}
