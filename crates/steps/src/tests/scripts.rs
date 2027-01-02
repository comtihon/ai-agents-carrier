use std::sync::Arc;

use carrier_core::model::{Owned, Ownership, ResourceKind};
use carrier_core::ports::{InlineScript, Repository, ScriptCapture, UsageLog, UsageRecord};
use carrier_core::step::{BuildContext, StepType};
use carrier_core::{json, Error};
use carrier_datasources::service::ScriptShelf;
use carrier_datasources::LibraryScript;
use carrier_store::MemoryStore;

use crate::scripts::{slugify, ScriptDefinition};
use crate::testing::{build, done, failed, ignored, library, python, run, step, workflow, FakeScripts, FakeStreams};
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
    let (update, _) = failed(&kind, missing.clone(), json!({})).await;
    assert_eq!(update["s"]["error"], "Script 'gone' not found in the library");
    let workflow = workflow(json!({}));
    let problems = kind.check_references(&step(&kind, missing), &BuildContext { workflow: &workflow }).await.unwrap();
    assert_eq!(problems, ["step 's': script 'gone' not found in the library"]);
}

#[derive(Default)]
struct Used(std::sync::Mutex<Vec<Option<String>>>);

#[async_trait::async_trait]
impl UsageLog for Used {
    async fn record(&self, usage: UsageRecord) {
        self.0.lock().unwrap().push(usage.key.script_id);
    }
}

#[tokio::test]
async fn only_scripts_of_the_library_that_exist_are_counted() {
    let (store, used) = (store_with("lib", "output = 1").await, Arc::new(Used::default()));
    let kind = Python::new(python(&store, Arc::default(), echo()).counted_by(used.clone()));
    for fields in [json!({"code": "inline"}), json!({"script_id": "gone"}), json!({"script_id": "lib"})] {
        run(&kind, fields, json!({})).await.unwrap();
    }
    assert_eq!(*used.0.lock().unwrap(), [Some("lib".to_owned())]);
}

#[tokio::test]
async fn a_stream_is_handed_over_as_records() {
    let (store, streams) = (MemoryStore::new(), Arc::new(FakeStreams::default()));
    let kind = kind(&store, &streams, echo());
    let state = json!({"rows": streams.put(json!([{"a": 1}, {"a": 2}])).await.to_state(), "x": 1});
    let update = done(&kind, json!({"code": "c", "stream": "rows"}), state.clone()).await;
    assert_eq!((&update["s"]["records"], &update["s"]["count"]), (&json!([{"a": 1}, {"a": 2}]), &json!(2)));
    let (update, _) = failed(&kind, json!({"code": "c", "over": "x"}), state).await;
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
async fn a_failing_script_fails_its_step_unless_ignored() {
    let (store, streams) = (MemoryStore::new(), Arc::default());
    let broken = FakeScripts::new(|_, _| Err(Error::Upstream("exited with code 1: boom".into())));
    let kind = kind(&store, &streams, broken);
    let recorded = json!({"s": {"error": "exited with code 1: boom"}});
    for fields in [
        json!({"code": "x"}),
        json!({"code": "x", "fail_on_error": true}),
        // An emptied field of the editor is none that somebody set.
        json!({"code": "x", "fail_on_error": null, "ignore_errors": ""}),
        json!({"code": "x", "fail_on_error": false, "ignore_errors": false}),
    ] {
        let (update, error) = failed(&kind, fields.clone(), json!({})).await;
        assert_eq!((&update, error.as_str()), (&recorded, "exited with code 1: boom"), "{fields}");
    }
    for fields in [
        json!({"code": "x", "ignore_errors": true}),
        json!({"code": "x", "fail_on_error": false}),
        json!({"code": "x", "fail_on_error": true, "ignore_errors": true}),
    ] {
        assert_eq!(ignored(&kind, fields.clone(), json!({})).await.0, recorded, "{fields}");
    }
    // A script that is not there is an error like any other.
    let (_, error) = failed(&kind, json!({"script_id": "gone"}), json!({})).await;
    assert_eq!(error, "Script 'gone' not found in the library");
}

#[tokio::test]
async fn failing_on_errors_leaves_a_good_result_alone() {
    let (store, streams) = (MemoryStore::new(), Arc::default());
    let kind = kind(&store, &streams, echo());
    let update = done(&kind, json!({"code": "fine", "fail_on_error": true}), json!({})).await;
    assert_eq!(update["s"]["code"], "fine");
}

#[tokio::test]
async fn inline_code_is_kept_in_the_library() {
    let (store, streams) = (MemoryStore::new(), Arc::default());
    let kind = kind(&store, &streams, echo());
    assert_eq!(kind.inline_script(&step(&kind, json!({"code": "output = 1"}))).as_deref(), Some("output = 1"));
    assert_eq!(kind.inline_script(&step(&kind, json!({}))), None);

    let library = library(&store);
    let capture = async |name: &str, code: &str, owner: &Ownership| {
        library.capture(InlineScript { key: "WF load", name, description: "Loads", code, owner }).await
    };
    let owned = |id: &str| Ownership { owner_id: Some(id.into()), ..Ownership::default() };
    assert_eq!(capture("Load", "output = 1", &owned("ann")).await.unwrap(), "wf-load");
    for (code, owner) in [("output = 1", owned("bob")), ("output = 2", owned("bob")), ("x", Ownership::default())] {
        let refused = capture("Load", code, &owner).await;
        assert!(matches!(refused, Err(Error::Forbidden(_))), "{refused:?}");
    }
    let created = library.find("wf-load").await.unwrap().unwrap();
    assert_eq!(created.code, "output = 1");
    capture("Load all", "output = 3", &owned("ann")).await.unwrap();
    let script = library.find("wf-load").await.unwrap().unwrap();
    assert_eq!((script.code.as_str(), script.name.as_str()), ("output = 3", "Load all"));
    assert_eq!((script.created_at, script.ownership), (created.created_at, owned("ann")));
    assert_eq!((slugify(" My Flow-Clean_up "), slugify("  ?? ")), ("my-flow-clean-up".into(), "script".into()));
}

#[tokio::test]
async fn racing_captures_leave_one_owner() {
    let library = library(&MemoryStore::new());
    let owners = ["ann", "bob"].map(|id| Ownership { owner_id: Some(id.into()), ..Ownership::default() });
    let [ann, bob] = [&owners[0], &owners[1]]
        .map(|owner| library.capture(InlineScript { key: "k", name: "n", description: "", code: "output = 1", owner }));
    let (ann, bob) = tokio::join!(ann, bob);
    assert!(ann.is_ok() != bob.is_ok(), "{ann:?} {bob:?}");
    let winner = if ann.is_ok() { &owners[0] } else { &owners[1] };
    assert_eq!(&library.find("k").await.unwrap().unwrap().ownership, winner);
}

#[tokio::test]
async fn carrier_publishes_scripts_that_belong_to_nobody() {
    let store = store_with("sheets-rows", "old").await;
    let library = library(&store);
    let script = |id, code: &str| LibraryScript { id, name: "Rows", description: "d", code: code.into() };
    library.put(script("sheets-rows", "new")).await.unwrap();
    let published = library.find("sheets-rows").await.unwrap().unwrap();
    assert_eq!((published.code.as_str(), &published.ownership), ("new", &Ownership::default()));
    library.put(script("sheets-rows", "new")).await.unwrap();
    assert_eq!(library.find("sheets-rows").await.unwrap().unwrap(), published);

    let owner = Ownership { owner_id: Some("ann".into()), ..Ownership::default() };
    let taken = InlineScript { key: "taken", name: "n", description: "", code: "mine", owner: &owner };
    library.capture(taken).await.unwrap();
    assert!(matches!(library.put(script("taken", "x")).await, Err(Error::Forbidden(_))));
}

#[test]
fn scripts_are_owned() {
    let now = chrono::Utc::now();
    let mut script = ScriptDefinition { name: "n".into(), ..ScriptDefinition::default() };
    script.stamp(None, now);
    let mut saved = script.clone();
    saved.stamp(Some(&script), now + chrono::TimeDelta::hours(1));
    assert_eq!((saved.created_at, saved.updated_at), (Some(now), Some(now + chrono::TimeDelta::hours(1))));
    assert_eq!((saved.standing().kind, Owned::name(&saved)), (ResourceKind::Script, "n"));
}
