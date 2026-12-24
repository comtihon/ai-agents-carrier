use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use carrier_core::model::{Caller, Permission};
use carrier_core::ports::{InlineScript, Repository, ScriptCapture};
use carrier_core::{json, Error, Result, Value};
use carrier_workflow::definition::{declared_edges, graph_view, implicit_edges, normalize_edges, Severity};
use carrier_workflow::Definitions;

use crate::support::{steps, user, workflow, World};

#[test]
fn implicit_edges_are_written_out_and_named() {
    let original = steps(json!([
        {"id": "a", "type": "work"},
        {"id": "fan", "type": "parallel"},
        {"id": "b", "type": "work", "next": "END"},
        {"id": "gate", "type": "switch", "routes": [{"when": "x", "next": "a"}, {"next": "nowhere"}]},
        {"id": "last", "type": "work"},
    ]));
    let mut normalized = original.clone();
    normalize_edges(&mut normalized);
    assert_eq!(normalized[0].next.as_deref(), Some("fan"));
    assert_eq!(normalized[1].config["targets"], json!(["b"]));
    assert_eq!(normalized[1].next, None);
    assert_eq!(normalized[2].next.as_deref(), Some("END"));
    assert_eq!(normalized[3].next, None);
    assert_eq!(normalized[4].next.as_deref(), Some("END"));

    let edge = |a: &str, b: &str| (a.to_owned(), b.to_owned());
    assert_eq!(implicit_edges(&original), [edge("a", "fan"), edge("fan", "b")].into());
    assert_eq!(declared_edges(&original), [edge("gate", "a")].into());

    let mut again = normalized.clone();
    normalize_edges(&mut again);
    assert_eq!(again, normalized);
}

#[test]
fn graph_view_has_the_wire_format_of_the_graph_route() {
    let view = graph_view(&workflow(json!({"id": "wf", "steps": [
        {"id": "b", "type": "work", "name": "Second", "next": "a"},
        {"id": "a", "type": "work"},
        {"id": "c", "type": "work"},
    ]})));
    assert_eq!(
        json!(view),
        json!({
            "id": "wf",
            "nodes": [
                {"id": "b", "type": "work", "name": "Second"},
                {"id": "a", "type": "work", "name": "a"},
                {"id": "c", "type": "work", "name": "c"},
            ],
            "edges": [{"source": "a", "target": "c"}, {"source": "b", "target": "a"}],
            "implicit_edges": [{"source": "a", "target": "c"}],
        })
    );
}

#[derive(Default)]
struct Library {
    scripts: Mutex<Vec<[String; 5]>>,
    broken: bool,
}

#[async_trait]
impl ScriptCapture for Library {
    async fn capture(&self, script: InlineScript<'_>) -> Result<String> {
        if self.broken {
            return Err(Error::Unavailable("no library".into()));
        }
        let InlineScript { key, name, description, code, owner } = script;
        let owner = owner.owner_id.as_deref().unwrap_or_default();
        self.scripts.lock().unwrap().push([key, name, description, code, owner].map(str::to_owned));
        Ok(format!("id of {key}"))
    }
}

#[tokio::test]
async fn saving_moves_inline_scripts_to_the_library() {
    let world = World::new();
    let definition = json!({"id": "My flow", "owner_id": "ada", "steps": [
        {"id": "Clean_up", "type": "work", "code": "output = 1"},
        {"id": "linked", "type": "work", "code": "output = 2", "script_id": "mine"},
        {"id": "blank", "type": "work", "code": "  "},
    ]});
    let library = Arc::new(Library::default());
    let definitions = Definitions::new(world.compiler.clone(), Some(library.clone()));
    let mut saved = workflow(definition.clone());
    definitions.prepare(&Caller::System, &mut saved).await.unwrap();
    assert_eq!(saved.steps[0].config["script_id"], "id of My flow-Clean_up");
    assert_eq!(saved.steps[1].config["script_id"], "mine");
    assert!(!saved.steps[2].config.contains_key("script_id"));
    let expected =
        ["My flow-Clean_up", "Clean_up", "Captured from step 'Clean_up' of workflow 'My flow'", "output = 1", "ada"];
    assert_eq!(*library.scripts.lock().unwrap(), [expected.map(str::to_owned)]);

    let broken = Arc::new(Library { broken: true, ..Library::default() });
    let mut saved = workflow(definition);
    Definitions::new(world.compiler.clone(), Some(broken)).prepare(&Caller::System, &mut saved).await.unwrap();
    assert!(!saved.steps[0].config.contains_key("script_id"));
    assert_eq!(saved.steps[0].next.as_deref(), Some("linked"));
}

#[tokio::test]
async fn definitions_that_cannot_run_are_refused_with_a_reason() {
    let world = World::new();
    let definitions = Definitions::new(world.compiler.clone(), None);
    let two_routes = json!([{"when": "a", "next": "x"}, {"next": "y"}]);
    let cases: [(Value, Value, &str); 11] = [
        (json!([{"id": "a", "type": "nope"}]), json!([]), "Unknown step type 'nope' in graph 'wf'"),
        (json!([{"id": "a", "type": "llm_structured"}]), json!([]), "uses the removed step type 'llm_structured'"),
        (json!([{"id": " ", "type": "work"}]), json!([]), "step 1 needs an id"),
        (json!([{"id": "a", "type": "work"}, {"id": "a", "type": "work"}]), json!([]), "step id 'a' is used twice"),
        (
            json!([{"id": "a", "type": "work", "routes": two_routes}]),
            json!([]),
            "Step 'a' (type=work) cannot have more than 1 route; only switch, langgraph-agent, claude-agent, \
             human_approval and dynamic support multiple routes.",
        ),
        (json!([{"id": "a", "type": "work", "broken": 1}]), json!([]), "step 'a' is broken"),
        (json!([{"id": "a", "type": "join", "failure_policy": "maybe"}]), json!([]), "step 'a' (type=join)"),
        (json!([{"id": "a", "type": "work"}]), json!([{"id": "a", "type": "notify"}]), "'a' is used twice"),
        (
            json!([{"id": "a", "type": "work"}]),
            json!([{"id": "f", "type": "work"}]),
            "on_finish step 'f' has type 'work'; on_finish allows github, notify",
        ),
        (json!([{"id": "a", "type": "work"}]), json!([{"id": "", "type": "notify"}]), "on_finish[0] needs an id"),
        (json!([{"id": "a", "type": "cron", "schedule": "often"}]), json!([]), "schedule 'often' must have 5 fields"),
    ];
    for (steps, on_finish, expected) in cases {
        let mut workflow = workflow(json!({"id": "wf", "steps": steps, "on_finish": on_finish}));
        let error = definitions.prepare(&Caller::System, &mut workflow).await.unwrap_err();
        assert!(matches!(&error, Error::Invalid(text) if text.contains(expected)), "{error} / {expected}");
    }
}

#[tokio::test]
async fn some_steps_only_an_administrator_may_save() {
    let world = World::new();
    let definitions = Definitions::new(world.compiler.clone(), None);
    let definition = json!({"id": "wf", "steps": [{"id": "a", "type": "work", "dangerous": true}]});
    let writer = user("ada", &[Permission::Write]);
    let refused = definitions.prepare(&writer, &mut workflow(definition.clone())).await;
    assert_eq!(refused, Err(Error::Forbidden("step 'a' needs an administrator".into())));
    let admin = user("eve", &[Permission::Write, Permission::Admin]);
    definitions.prepare(&admin, &mut workflow(definition)).await.unwrap();
}

#[tokio::test]
async fn every_problem_of_every_stored_workflow_is_reported() {
    let world = World::new();
    world.save(json!({"id": "fine", "steps": [{"id": "a", "type": "work"}]})).await;
    let steps = json!([
        {"id": "t", "type": "cron", "schedule": "often"},
        {"id": "gate", "type": "switch", "routes": [{"when": "a.b ==", "next": "END"}]},
        {"id": "old", "type": "llm_structured"},
        {"id": "odd", "type": "work", "broken": true},
    ]);
    let finish = json!([{"id": "tell", "type": "notify", "when": "x ==="}]);
    world.save(json!({"id": "bad", "enabled": false, "steps": steps, "on_finish": finish})).await;
    world.save(json!({"id": "twice", "steps": [{"id": "a", "type": "work"}, {"id": "a", "type": "work"}]})).await;
    let definitions = Definitions::new(world.compiler.clone(), None);
    let workflows = world.store.repository::<carrier_core::model::WorkflowDefinition>();
    let problems = definitions.check_stored(&workflows).await.unwrap();
    let mut found: Vec<_> = problems.iter().map(|p| (p.workflow_id.as_str(), p.step_id.as_deref())).collect();
    found.sort_unstable();
    let bad = ["gate", "odd", "old", "t", "tell"].map(|step| ("bad", Some(step)));
    assert_eq!(found, [&bad[..], &[("twice", None)]].concat(), "{problems:?}");
    let old = problems.iter().find(|p| p.step_id.as_deref() == Some("old")).unwrap();
    assert!(old.message.contains("removed step type"));
}

#[tokio::test]
async fn stored_schedules_that_moved_are_noticed() {
    let world = World::new();
    let cron = |id: &str, schedule: &str| json!({"id": id, "type": "cron", "schedule": schedule});
    let days = [cron("week", "0 9 * * 1-5"), cron("names", "0 9 * * mon-fri"), cron("both", "0 9 1 * mon")];
    let other = [json!({"id": "often", "type": "cron", "every": "5m"}), json!({"id": "w", "type": "work"})];
    let steps = [&days[..], &other[..]].concat();
    world.save(json!({"id": "wf", "steps": steps})).await;
    let definitions = Definitions::new(world.compiler.clone(), None);
    let workflows = world.store.repository::<carrier_core::model::WorkflowDefinition>();
    let problems = definitions.check_stored(&workflows).await.unwrap();
    let found: Vec<_> = problems.iter().map(|p| (p.severity, p.step_id.as_deref())).collect();
    assert_eq!(found, [(Severity::Notice, Some("week")), (Severity::Notice, Some("both"))], "{problems:?}");
    assert_eq!(serde_json::to_value(&problems[0]).unwrap()["severity"], "notice");
    assert!(problems[0].message.contains("Tue,Wed,Thu,Fri,Sat"), "{problems:?}");
    let workflow = workflows.get("wf").await.unwrap().unwrap();
    assert!(definitions.problems(&workflow).await.is_empty());
}
