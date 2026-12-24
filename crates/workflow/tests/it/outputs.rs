use std::sync::Arc;

use carrier_core::interrupt::{Decision, Resume};
use carrier_core::model::{Caller, RunStatus};
use carrier_core::ports::{BlobStore, RunResumer};
use carrier_core::{json, Error, Object, Value};
use carrier_graph::Checkpointer;
use carrier_store::memory::MemoryBlobStore;
use carrier_workflow::outputs::{input_snapshot, named_keys, Origin, OutputLimits, OutputRef, Reads, StepOutputs};
use futures::TryStreamExt;

use crate::support::{eventually, steps, World};

const ORIGIN: Origin<'static> = Origin { run_id: "r1", step_id: "fetch", step_type: "work", visit: 1 };

fn object(value: Value) -> Object {
    value.as_object().unwrap().clone()
}

fn big() -> String {
    "x".repeat(1000)
}

async fn text(blobs: &MemoryBlobStore, key: &str) -> String {
    let chunks: Vec<Vec<u8>> = blobs.read(key).await.unwrap().try_collect().await.unwrap();
    String::from_utf8(chunks.concat()).unwrap()
}

#[tokio::test]
async fn a_large_output_becomes_a_reference_to_a_readable_file() {
    let blobs = MemoryBlobStore::default();
    let outputs = StepOutputs::new(Arc::new(blobs.clone()), OutputLimits::default());
    let list = json!({"text": "```json\n{}\n```", "pad": big()});
    let update = object(json!({"rows": list, "ok": true, "_private": big(), "error": big()}));
    let state = outputs.offload(ORIGIN, update.clone()).await.unwrap();
    assert_eq!((&state["ok"], &state["_private"], &state["error"]), (&json!(true), &json!(big()), &json!(big())));
    let reference = OutputRef::of(&state["rows"]).unwrap();
    assert_eq!(reference.field, "rows");
    assert_eq!((reference.kind.as_str(), reference.items, reference.sha256.len()), ("dict", Some(2), 64));
    assert_eq!(state["rows"]["__ref__"], true);
    assert!(reference.key.starts_with("runs/r1/fetch-") && reference.key.ends_with(".md"), "{}", reference.key);

    let file = text(&blobs, &reference.key).await;
    assert!(
        file.starts_with("# Step output: fetch\n\n- step: `fetch`\n- type: `work`\n- run: `r1`\n- iteration: 1\n"),
        "{file}"
    );
    assert!(file.contains("`ok`") && !file.contains("_private"));

    // Another process, without the cache.
    let fresh = StepOutputs::new(Arc::new(blobs.clone()), OutputLimits::default());
    assert_eq!(fresh.resolve("next", &state, &Reads::All).await.unwrap(), update);
    assert_eq!(fresh.resolve("next", &state, &Reads::Keys(["ok".to_owned()].into())).await.unwrap(), state);
    let again = Origin { visit: 2, ..ORIGIN };
    let second = outputs.offload(again, update).await.unwrap();
    assert!(second["rows"]["key"].as_str().unwrap().starts_with("runs/r1/fetch-2-"));
}

#[tokio::test]
async fn the_reference_measures_the_spaced_json_text() {
    let limits = OutputLimits { inline_bytes: 0, ..OutputLimits::default() };
    let outputs = StepOutputs::new(Arc::new(MemoryBlobStore::default()), limits);
    let state = outputs.offload(ORIGIN, object(json!({"v": {"a": [1, 2], "b": "ü"}}))).await.unwrap();
    let text = r#"{"a": [1, 2], "b": "ü"}"#;
    assert_eq!((&state["v"]["preview"], &state["v"]["bytes"]), (&json!(text), &json!(text.len())));
}

#[tokio::test]
async fn streams_are_left_alone() {
    let outputs = StepOutputs::new(Arc::new(MemoryBlobStore::default()), OutputLimits::default());
    let stream = json!({"rows": {
        "__stream__": 1, "id": "s1", "source_id": "db", "operation": "query", "uri": "memory:///s1",
        "items": 3, "bytes": 10, "sha256": "", "truncated": false, "created_at": "2026-01-01T00:00:00Z",
        "preview": [{"text": big()}],
    }});
    let update = object(stream);
    assert_eq!(outputs.offload(ORIGIN, update.clone()).await.unwrap(), update);
}

#[tokio::test]
async fn loading_is_capped_and_missing_files_are_explained() {
    let blobs = MemoryBlobStore::default();
    let limits = OutputLimits { resolve_bytes: 1500, cache_bytes: 0, ..OutputLimits::default() };
    let outputs = StepOutputs::new(Arc::new(blobs.clone()), limits);
    let state = outputs.offload(ORIGIN, object(json!({"a": big(), "b": big()}))).await.unwrap();
    let error = outputs.resolve("sum", &state, &Reads::All).await.unwrap_err().to_string();
    assert!(
        error.contains("step 'sum' would load 2004 bytes") && error.contains("STEP_INPUT_HYDRATE_MAX_BYTES"),
        "{error}"
    );
    let one = Reads::Keys(["a".to_owned()].into());
    assert_eq!(outputs.resolve("sum", &state, &one).await.unwrap()["a"], json!(big()));

    blobs.delete_prefix("runs/r1/").await.unwrap();
    let error = outputs.resolve("sum", &state, &one).await.unwrap_err();
    assert!(!matches!(error, Error::Invalid(_)));
    assert!(error.to_string().contains("could not be read"), "{error}");
    assert!(error.to_string().contains("stored step output 'runs/r1/fetch-"), "{error}");
}

#[tokio::test]
async fn a_response_resolves_what_fits_and_links_the_rest() {
    let outputs = StepOutputs::new(Arc::new(MemoryBlobStore::default()), OutputLimits::default());
    let state = outputs.offload(ORIGIN, object(json!({"a": big(), "b": big()}))).await.unwrap();
    let mut budget = 1500;
    let link = |r: &OutputRef| Some(format!("/files/{}", r.field));
    let shown = outputs.for_display(state, &mut budget, &link).await;
    assert_eq!((&shown["a"], &shown["b"]["download_url"], budget), (&json!(big()), &json!("/files/b"), 498));
}

#[test]
fn a_step_reads_what_its_templates_and_conditions_name() {
    let step = &steps(json!([{
        "id": "s", "type": "work", "when": "ready and not done", "prompt": "Use {plan.steps[0]} of {{repo}}",
        "nested": [{"path": "result.items"}], "next": "fetch", "targets": ["other"], "description": "about secrets",
        "routes": [{"when": "score > 3", "next": "later"}],
    }]))[0];
    let keys = named_keys(step);
    for key in ["ready", "done", "plan", "repo", "result", "score"] {
        assert!(keys.contains(key), "{key}: {keys:?}");
    }
    for key in ["fetch", "other", "secrets", "later"] {
        assert!(!keys.contains(key), "{key}: {keys:?}");
    }
    let state = object(json!({"plan": "short", "repo": "y".repeat(5000), "unrelated": 1, "__x": 1}));
    let snapshot = input_snapshot(step, &state);
    assert_eq!(snapshot.keys().collect::<Vec<_>>(), ["plan", "repo"]);
    assert_eq!((&snapshot["repo"]["__truncated__"], &snapshot["repo"]["bytes"]), (&json!(true), &json!(5002)));
}

#[tokio::test]
async fn steps_see_values_while_the_run_document_keeps_references() {
    let world = World::new();
    let run = world
        .run(json!([
            {"id": "fetch", "type": "work", "set": {"data": {"n": 7, "pad": big()}, "other": big()}},
            {"id": "gate", "type": "switch", "routes": [{"when": "data['n'] == 7", "next": "guarded"}, {"next": "END"}]},
            {"id": "guarded", "type": "work", "when": "data", "prompt": "{data}"},
            {"id": "code", "type": "script"},
        ]))
        .await;
    assert_eq!(run.status, RunStatus::Completed, "{:?}", run.state["error"]);
    let (guarded, code) = (world.script.seen("guarded"), world.script.seen("code"));
    assert_eq!((&guarded["data"]["n"], &guarded["other"]["__ref__"]), (&json!(7), &json!(true)));
    assert_eq!(code["other"], json!(big()));
    assert_eq!(run.state["data"]["__ref__"], true);
    assert_eq!(run.step_outputs["fetch"]["other"]["__ref__"], true);
    assert_eq!(run.step_inputs["guarded"]["data"]["__ref__"], true);
    assert!(run.step_inputs["guarded"].get("other").is_none());
}

#[tokio::test]
async fn references_resolve_on_another_replica_after_a_pause() {
    let world = World::new();
    let run = world
        .run(json!([
            {"id": "fetch", "type": "work", "set": {"data": big()}},
            {"id": "ok", "type": "human_approval"},
            {"id": "use", "type": "work", "prompt": "{data}"},
        ]))
        .await;
    let peer = world.peer("b");
    peer.runs.approve(&Caller::System, &run.id, Decision::default()).await.unwrap();
    assert_eq!(peer.settled(&run.id).await.status, RunStatus::Completed);
    assert_eq!(peer.script.seen("use")["data"], json!(big()));
}

#[tokio::test]
async fn a_missing_file_fails_the_step_that_needs_it() {
    let world = World::new();
    let run = world
        .run(json!([
            {"id": "fetch", "type": "work", "set": {"data": big()}},
            {"id": "ok", "type": "human_approval"},
            {"id": "use", "type": "work", "prompt": "{data}"},
        ]))
        .await;
    world.blobs.delete_prefix(&format!("runs/{}/", run.id)).await.unwrap();
    let peer = world.peer("b");
    peer.runs.approve(&Caller::System, &run.id, Decision::default()).await.unwrap();
    let run = peer.settled(&run.id).await;
    assert_eq!((run.status, peer.script.count("use")), (RunStatus::Failed, 0));
    assert!(run.state["error"].as_str().unwrap().contains("could not be read"), "{:?}", run.state["error"]);
}

#[tokio::test]
async fn many_large_outputs_keep_the_run_document_small() {
    let world = World::new();
    let steps: Vec<Value> =
        (0..60).map(|i| json!({"id": format!("s{i}"), "type": "work", "fill": {format!("k{i}"): 50_000}})).collect();
    let run = world.run(json!(steps)).await;
    assert_eq!(run.status, RunStatus::Completed);
    let bytes = serde_json::to_string(&run).unwrap().len();
    assert!(bytes < 200_000, "{bytes}");
}

#[tokio::test]
async fn a_guard_looks_at_the_stored_value_not_at_its_reference() {
    let world = World::new().with_limits(OutputLimits { inline_bytes: 0, ..OutputLimits::default() });
    let run = world
        .run(json!([
            {"id": "a", "type": "work", "set": {"no": false, "yes": true}},
            {"id": "b", "type": "work", "when": "no"},
            {"id": "c", "type": "work", "when": "yes"},
        ]))
        .await;
    assert_eq!(run.state["no"]["__ref__"], true);
    assert_eq!((world.script.count("b"), world.script.count("c")), (0, 1));
}

#[tokio::test]
async fn known_secrets_reach_neither_state_nor_files_nor_errors() {
    let secret = "s3cr3t-token-for-this-test";
    carrier_net::mask::masker().add(secret);
    let world = World::new();
    let steps = json!([
        {"id": "a", "type": "script"},
        {"id": "b", "type": "work", "fail": "call failed"},
    ]);
    world.save(json!({"id": "wf", "steps": steps})).await;
    world.script.secrets.lock().unwrap().extend([("a".into(), secret.into()), ("b".into(), secret.into())]);
    let id = world.start_saved("wf").await;
    let run = world.settled(&id).await;
    assert_eq!(run.status, RunStatus::Failed);
    assert!(run.state["leak"].is_string());
    assert!(!serde_json::to_string(&run).unwrap().contains(secret));
    let files = world.blobs.list(&format!("runs/{id}/a-")).await.unwrap();
    assert_eq!(files.len(), 1);
    assert!(!text(&world.blobs, &files[0].0).await.contains(secret));
    let checkpoint = world.store.checkpointer().load(&id).await.unwrap().unwrap();
    assert!(!serde_json::to_string(&checkpoint).unwrap().contains(secret));
}

#[tokio::test]
async fn a_secret_an_agent_echoes_is_masked_before_it_is_stored() {
    let secret = "another-s3cr3t-for-this-test";
    carrier_net::mask::masker().add(secret);
    let world = World::new();
    let id =
        world.run(json!([{"id": "code", "type": "agent"}, {"id": "slow", "type": "work", "block": true}])).await.id;
    world
        .runs
        .resume(&id, None, Resume::AgentOutput { output: object(json!({"log": format!("used {secret}")})) })
        .await
        .unwrap();
    eventually("the next step runs", || async { world.script.count("slow") == 1 }).await;
    let checkpoint = world.store.checkpointer().load(&id).await.unwrap().unwrap();
    assert!(!serde_json::to_string(&checkpoint).unwrap().contains(secret));
    let seen = world.script.seen("code");
    assert!(!json!(seen).to_string().contains(secret));
    assert!(world.script.seen("slow")["code"]["log"].as_str().unwrap().starts_with("used "));
    world.script.gate.add_permits(1);
    assert_eq!(world.settled(&id).await.status, RunStatus::Completed);
}

#[tokio::test]
async fn outputs_of_a_retried_loop_do_not_replace_earlier_ones() {
    let outputs = StepOutputs::new(Arc::new(MemoryBlobStore::default()), OutputLimits::default());
    let before = outputs.offload(ORIGIN, object(json!({"a": big()}))).await.unwrap();
    // The same visit number again, as after a retry.
    let mut state = outputs.offload(ORIGIN, object(json!({"b": big()}))).await.unwrap();
    state.extend(before);
    let resolved = outputs.resolve("next", &state, &Reads::All).await.unwrap();
    assert_eq!((&resolved["a"], &resolved["b"]), (&json!(big()), &json!(big())));
}
