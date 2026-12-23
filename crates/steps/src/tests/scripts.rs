use std::sync::Arc;

use carrier_core::model::Ownership;
use carrier_core::ports::Repository;
use carrier_core::step::{BuildContext, StepType};
use carrier_core::{json, Error};
use carrier_store::MemoryStore;

use crate::scripts::{slugify, ScriptDefinition};
use crate::testing::{build, done, library, python, step, workflow, FakeScripts, FakeStreams};
use crate::Python;

/// Scripts that return what they were given.
fn echo() -> FakeScripts {
    FakeScripts::new(|request, records| {
        Ok(json!({
            "code": request.code, "runtime": request.runtime, "records": records,
            "count": request.globals.get("stream_records"), "n": request.globals["state"]["n"],
            "timeout": request.timeout.as_secs(),
        }))
    })
}

fn kind(store: &MemoryStore, streams: &Arc<FakeStreams>, scripts: FakeScripts) -> Python {
    Python::new(python(store, Arc::clone(streams), scripts))
}

async fn store_with(id: &str, code: &str) -> MemoryStore {
    let store = MemoryStore::new();
    let script = ScriptDefinition { id: id.into(), code: code.into(), ..ScriptDefinition::default() };
    store.repository::<ScriptDefinition>().insert(&script).await.unwrap();
    store
}

#[tokio::test]
async fn code_comes_from_the_library_or_the_step() {
    let (store, streams) = (store_with("lib", "output = 1").await, Arc::default());
    let kind = kind(&store, &streams, echo());
    let update = done(&kind, json!({"output_key": "o", "code": "inline"}), json!({"n": 4})).await;
    assert_eq!(
        (&update["o"]["code"], &update["o"]["n"], &update["o"]["timeout"]),
        (&json!("inline"), &json!(4), &json!(60))
    );
    let fields = json!({"script_id": "lib", "code": "stale", "sandbox_runtime": "k8s", "timeout_seconds": 5});
    let update = done(&kind, fields, json!({})).await;
    assert_eq!((&update["s"]["code"], &update["s"]["runtime"]), (&json!("output = 1"), &json!("k8s")));
    assert_eq!(update["s"]["timeout"], 5);

    let missing = json!({"script_id": "gone"});
    let update = done(&kind, missing.clone(), json!({})).await;
    assert_eq!(update["s"]["error"], "Script 'gone' not found in the library");
    let workflow = workflow(json!({}));
    let problems = kind.check_references(&step(&kind, missing), &BuildContext { workflow: &workflow }).await.unwrap();
    assert_eq!(problems, ["step 's': script 'gone' not found in the library"]);
}

#[tokio::test]
async fn a_stream_is_handed_over_as_records() {
    let (store, streams) = (MemoryStore::new(), Arc::new(FakeStreams::default()));
    let kind = kind(&store, &streams, echo());
    let state = json!({"rows": streams.put(json!([{"a": 1}, {"a": 2}])).await.to_state(), "x": 1});
    let update = done(&kind, json!({"code": "c", "stream": "rows"}), state.clone()).await;
    assert_eq!((&update["s"]["records"], &update["s"]["count"]), (&json!([{"a": 1}, {"a": 2}]), &json!(2)));
    let update = done(&kind, json!({"code": "c", "over": "x"}), state).await;
    assert!(update["s"]["error"].as_str().unwrap().contains("does not hold a data source result reference"));
}

#[tokio::test]
async fn leaving_the_sandbox_needs_an_administrator() {
    let (store, streams) = (MemoryStore::new(), Arc::default());
    let kind = kind(&store, &streams, echo());
    for (sandbox, runs, admin) in [(json!(false), json!("host"), true), (json!(null), json!("c"), false)] {
        let fields = json!({"code": "c", "sandbox": sandbox});
        assert_eq!(kind.admin_only(&step(&kind, fields.clone())).is_some(), admin);
        let output = done(&kind, fields, json!({})).await["s"].clone();
        assert_eq!(output.get("code").cloned().unwrap_or(output), runs);
    }
    for (fields, message) in [
        (json!({"sandbox_runtime": "vm"}), "Unknown sandbox runtime 'vm'"),
        (json!({"workspace": {"bucket": "b"}}), "needs `bucket` and `path`"),
        (json!({"workspace": {"bucket": "b", "path": "p"}}), "sandbox_runtime 'docker' or 'k8s'"),
        (
            json!({"workspace": {"bucket": "b", "path": "p"}, "sandbox_runtime": "k8s", "sandbox": false}),
            "needs a sandboxed step",
        ),
    ] {
        let error = build(&kind, fields).err().unwrap().to_string();
        assert!(error.contains(message), "{error}");
    }
}

#[tokio::test]
async fn a_failing_script_is_recorded() {
    let (store, streams) = (MemoryStore::new(), Arc::default());
    let kind = kind(&store, &streams, FakeScripts::new(|_, _| Err(Error::Upstream("exited with code 1: boom".into()))));
    assert_eq!(done(&kind, json!({"code": "x"}), json!({})).await, json!({"s": {"error": "exited with code 1: boom"}}));
}

#[tokio::test]
async fn inline_code_is_kept_in_the_library() {
    let (store, streams) = (MemoryStore::new(), Arc::default());
    let kind = kind(&store, &streams, echo());
    assert_eq!(kind.inline_script(&step(&kind, json!({"code": "output = 1"}))).as_deref(), Some("output = 1"));
    assert_eq!(kind.inline_script(&step(&kind, json!({}))), None);

    let library = library(&store);
    let owned = |id: &str| Ownership { owner_id: Some(id.into()), ..Ownership::default() };
    library.capture("wf-load", "Load", "Loads", "output = 1", &owned("ann")).await.unwrap();
    for code in ["output = 1", "output = 2"] {
        let refused = library.capture("wf-load", "Load", "Loads", code, &owned("bob")).await;
        assert!(matches!(refused, Err(Error::Forbidden(_))), "{refused:?}");
    }
    let created = library.find("wf-load").await.unwrap().unwrap();
    library.capture("wf-load", "Load all", "Loads", "output = 3", &owned("ann")).await.unwrap();
    let script = library.find("wf-load").await.unwrap().unwrap();
    assert_eq!((script.code.as_str(), script.name.as_str()), ("output = 3", "Load all"));
    assert_eq!((script.created_at, script.ownership), (created.created_at, owned("ann")));
    assert_eq!((slugify(" My Flow-Clean_up "), slugify("  ?? ")), ("my-flow-clean-up".into(), "script".into()));
}
