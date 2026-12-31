//! The same requests as `python/golden.py`, compared with what the Python app
//! answered. It is no longer in the repository: to regenerate `answers.json`
//! after changing `script.json`, see there.

use std::collections::BTreeMap;

use carrier_core::{json, Value};
use carrier_server::app::Foundation;
use carrier_store::Store;
use regex::Regex;

use crate::support::Api;

/// Places in answers that are not compared: request, pointer, why.
const DIFFERENT: &[(&str, &str, &str)] = &[
    ("run waits", "/approval_request", "new: an answer names the request it was given on"),
    ("runs, one", "/runs/0/approval_request", "new: an answer names the request it was given on"),
    ("agents, bad view", "/detail/0/ctx", "clients read `msg`, which says the same"),
    ("workflow without id", "/detail/0/input", "clients do not read their own input back"),
    ("run waits", "/steps/0/input", "nothing recorded yet is an empty object"),
    ("runs, one", "/runs/0/steps/0/input", "nothing recorded yet is an empty object"),
    ("run waits", "/steps/0/status", WAITS),
    ("runs, one", "/runs/0/steps/0/status", WAITS),
    ("run groups", "/groups/0/latest/steps/0/status", WAITS),
    ("who am i", "/approvals", NEW),
    ("agent create", "/system", NEW),
    ("agent get", "/system", NEW),
    ("agent update", "/system", NEW),
    ("agents, one", "/0/system", NEW),
    ("agents, summary", "/0/system", NEW),
    ("workflows, one", "/0/system", NEW),
    ("workflows, one", "/0/starred", NEW),
    ("run waits", "/can_approve", NEW),
    ("runs, one", "/runs/0/can_approve", NEW),
    ("run groups", "/groups/0/latest/can_approve", NEW),
    ("approvals count", "/runs", NEW),
];

pub const NEW: &str = "a field the Python app never had";

const WAITS: &str = "a step that waits says so; clients know the status";

struct Normaliser {
    time: Regex,
    uuid: Regex,
    saved: BTreeMap<String, String>,
}

impl Normaliser {
    fn text(&self, text: &str) -> String {
        let mut text = text.to_owned();
        for (name, value) in &self.saved {
            text = text.replace(value.as_str(), &format!("<{name}>"));
        }
        self.uuid.replace_all(&self.time.replace_all(&text, "<time>"), "<uuid>").into_owned()
    }

    fn value(&self, value: &Value) -> Value {
        match value {
            Value::Object(fields) => {
                let field = |(key, value): (&String, &Value)| {
                    (key.clone(), if key == "latency_ms" { json!("<ms>") } else { self.value(value) })
                };
                Value::Object(fields.iter().map(field).collect())
            }
            Value::Array(items) => items.iter().map(|item| self.value(item)).collect(),
            Value::String(text) => self.text(text).into(),
            other => other.clone(),
        }
    }
}

/// Every place where the two differ, as `pointer: python -> here`.
fn differences(at: &str, python: &Value, here: &Value, found: &mut Vec<String>) {
    match (python, here) {
        (Value::Object(a), Value::Object(b)) => {
            for key in a.keys().chain(b.keys().filter(|key| !a.contains_key(*key))) {
                match (a.get(key), b.get(key)) {
                    (Some(a), Some(b)) => differences(&format!("{at}/{key}"), a, b, found),
                    (Some(a), None) => found.push(format!("{at}/{key}: {a} -> missing")),
                    (None, b) => found.push(format!("{at}/{key}: missing -> {}", b.unwrap_or(&Value::Null))),
                }
            }
        }
        (Value::Array(a), Value::Array(b)) if a.len() == b.len() => {
            for (i, (a, b)) in a.iter().zip(b).enumerate() {
                differences(&format!("{at}/{i}"), a, b, found);
            }
        }
        (Value::Number(a), Value::Number(b)) if a.as_f64() == b.as_f64() => {}
        (a, b) if a == b => {}
        (a, b) => found.push(format!("{at}: {a} -> {b}")),
    }
}

const VARS: [(&str, &str); 1] = [("OPENAI_API_KEY", "sk-unit-test-openai")];

#[tokio::test]
async fn answers_are_those_of_the_python_app() {
    compare(&Api::new(&VARS).await).await;
}

/// The same on a database, which rounds times and drops what it cannot hold.
#[tokio::test]
async fn answers_are_the_same_on_mongodb() {
    let Ok(uri) = std::env::var("CARRIER_TEST_MONGO_URI") else {
        assert!(std::env::var_os("CARRIER_REQUIRE_MONGO").is_none(), "CARRIER_TEST_MONGO_URI is not set");
        return;
    };
    let database = format!("carrier_server_golden_{}", uuid::Uuid::new_v4().simple());
    let store = Store::mongo(&uri, &database).await.unwrap();
    store.ensure_indexes().await.unwrap();
    let mut foundation = Foundation::memory(&VARS).unwrap();
    foundation.workflows = store.repository();
    foundation.store = store;
    let api = Api::from(foundation, Vec::new()).await;
    // Dropped after a failed comparison as well.
    let compared = tokio::spawn(async move { compare(&api).await }).await;
    mongodb::Client::with_uri_str(&uri).await.unwrap().database(&database).drop().await.unwrap();
    compared.unwrap();
}

async fn compare(api: &Api) {
    let (script, answers) =
        (include_str!("../fixtures/golden/script.json"), include_str!("../fixtures/golden/answers.json"));
    compare_script(api, script, answers, DIFFERENT).await;
}

/// `body` with the saved values in place of their `{name}`.
fn filled(body: &Value, saved: &BTreeMap<String, String>) -> Value {
    match body {
        Value::Object(fields) => fields.iter().map(|(key, value)| (key.clone(), filled(value, saved))).collect(),
        Value::String(text) => {
            saved.iter().fold(text.clone(), |text, (name, value)| text.replace(&format!("{{{name}}}"), value)).into()
        }
        other => other.clone(),
    }
}

/// Send the requests of `script` and compare with what `python/golden.py`
/// recorded in `answers`, but for the places in `different`.
pub async fn compare_script(api: &Api, script: &str, answers: &str, different: &[(&str, &str, &str)]) {
    let script: Vec<Value> = serde_json::from_str(script).unwrap();
    let answers: Value = serde_json::from_str(answers).unwrap();
    let mut normaliser = Normaliser {
        time: Regex::new(r"\d{4}-\d\d-\d\d[T ]\d\d:\d\d:\d\d(\.\d+)?(Z|[+-]\d\d:\d\d)?").unwrap(),
        uuid: Regex::new("[0-9a-f]{8}-?[0-9a-f]{4}-?[0-9a-f]{4}-?[0-9a-f]{4}-?[0-9a-f]{12}").unwrap(),
        saved: BTreeMap::new(),
    };
    let mut found = Vec::new();
    for step in &script {
        let name = step["name"].as_str().unwrap();
        let (method, path) =
            ["get", "post", "put", "delete"].iter().find_map(|m| Some((m, step[m].as_str()?))).unwrap();
        let mut path = path.to_owned();
        for (name, value) in &normaliser.saved {
            path = path.replace(&format!("{{{name}}}"), value);
        }
        if step["root"] != true {
            path = format!("/api/v1{path}");
        }
        if let Some(until) = step["until"].as_object() {
            for (field, wanted) in until {
                api.until(&path, field, wanted.as_str().unwrap()).await;
            }
        }
        let body = step.get("body").map(|body| filled(body, &normaliser.saved));
        let reply = api.call(&method.to_uppercase(), &path, body.as_ref()).await;
        let body = reply.json();
        for (name, field) in step["save"].as_object().into_iter().flatten() {
            let value = body.pointer(field.as_str().unwrap()).and_then(Value::as_str);
            let value = value.unwrap_or_else(|| panic!("{path}: no {field} in {body}"));
            normaliser.saved.insert(name.clone(), value.to_owned());
        }
        let mut python = answers[name].clone();
        // Seeded by the agents plugin, which these tests build without.
        if let Some(entries) = python["body"].as_array_mut() {
            entries.retain(|entry| entry["builtin"] != true);
        }
        let mut here = Vec::new();
        differences("status", &python["status"], &json!(reply.status.as_u16()), &mut here);
        if step["status_only"] != true {
            differences("", &python["body"], &normaliser.value(&body), &mut here);
        }
        let deliberate = |place: &String| {
            different.iter().any(|(request, pointer, _)| *request == name && place.starts_with(&format!("{pointer}:")))
        };
        found.extend(here.into_iter().filter(|place| !deliberate(place)).map(|place| format!("{name}: {place}")));
    }
    assert!(found.is_empty(), "{} differences (python -> here):\n{}", found.len(), found.join("\n"));
}
