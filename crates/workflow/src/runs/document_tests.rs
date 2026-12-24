use std::collections::BTreeSet;

use carrier_core::model::RunnerWorkspace;
use carrier_store::MemoryStore;
use futures::FutureExt;
use tokio_util::sync::CancellationToken;

use super::*;

fn object(value: Value) -> Object {
    value.as_object().unwrap().clone()
}

async fn writer(store: &MemoryStore, state: Value) -> RunWriter {
    let run = Run { state: object(state), ..Run::new("r", "w", "go") };
    store.runs().create(&run).await.unwrap();
    RunWriter::new(Arc::new(store.runs()), &run)
}

async fn stored(store: &MemoryStore) -> Run {
    store.runs().get("r").await.unwrap().unwrap()
}

/// What agents, callbacks and people write between the read and the write of
/// an edit. The store in memory answers at once, so a change can do it.
fn meanwhile(store: &MemoryStore, fields: Value) {
    store.runs().patch("r", object(fields)).now_or_never().unwrap().unwrap();
}

#[tokio::test]
async fn an_edit_leaves_alone_what_others_wrote_since_it_read_the_run() {
    let store = MemoryStore::new();
    let writer = writer(&store, json!({"_pending_question": "Sure?", "_queue_wait_a": 1, "x": 1})).await;
    let run = writer
        .edit(|run| {
            meanwhile(
                &store,
                json!({"state._pending_answer": "yes", "dynamic.d": {"jobs": 1}, "agent_url": "http://a"}),
            );
            let gone = ["_pending_question".to_owned(), "_queue_wait_a".to_owned()];
            store.runs().unset_state("r", &gone).now_or_never().unwrap().unwrap();
            let recorded_at = Utc::now();
            let workspace =
                RunnerWorkspace { step_id: "a".into(), runner_id: "m".into(), dir: "/w".into(), recorded_at };
            store.runs().add_workspace("r", &workspace).now_or_never().unwrap().unwrap();
            run.state.insert("x".into(), json!(2));
            run.current_step = Some("a".into());
        })
        .await
        .unwrap();
    assert_eq!(run.state["x"], 2);
    let run = stored(&store).await;
    assert_eq!(Value::Object(run.state), json!({"x": 2, "_pending_answer": "yes"}));
    assert_eq!((run.current_step.as_deref(), run.agent_url.as_deref()), (Some("a"), Some("http://a")));
    assert_eq!((Value::Object(run.dynamic), run.runner_workspaces.len()), (json!({"d": {"jobs": 1}}), 1));
}

fn projection(writer: &RunWriter) -> Projection {
    let mailbox = Mailbox::new(Arc::new(MemoryStore::new().key_values()));
    Projection::new(writer.clone(), &[], mailbox, Tracer::default())
}

/// The state of the checkpoint after commit `n`.
fn checkpoint(n: u32) -> Checkpoint {
    let state = json!({"request": "go", "n": n, (format!("only_{n}")): true});
    Checkpoint { seq: n.into(), ..Checkpoint::at("r", Some("x"), object(state)) }
}

fn finished(n: u32) -> Event {
    Event::Finished { node: format!("s{}", n % 3), result: StepResult::Done, update: object(json!({"n": n})) }
}

/// Commits of one branch against the live writers of others, on real threads.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn commits_do_not_undo_live_writes() {
    const COMMITS: u32 = 2000;
    let store = MemoryStore::new();
    let writer = writer(&store, json!({"request": "go"})).await;
    let busy = CancellationToken::new();
    let live = ["_pending_answer", "_agent_progress_a", "_quota_checkpoint_a", "_live_token_usage_b"].map(|key| {
        let (runs, busy) = (store.runs(), busy.clone());
        tokio::spawn(async move {
            let mut round = 0;
            while !busy.is_cancelled() || round < 100 {
                round += 1;
                runs.patch("r", object(json!({ (format!("state.{key}")): round }))).await.unwrap();
                tokio::task::yield_now().await;
                let state = runs.get("r").await.unwrap().unwrap().state;
                assert_eq!(state.get(key), Some(&json!(round)), "{key} was undone");
                runs.unset_state("r", &[key.to_owned()]).await.unwrap();
                tokio::task::yield_now().await;
                let state = runs.get("r").await.unwrap().unwrap().state;
                assert_eq!(state.get(key), None, "{key} came back");
            }
        })
    });
    let projection = projection(&writer);
    for n in 1..=COMMITS {
        projection.on_commit(&checkpoint(n), &[finished(n)]).await.unwrap();
        tokio::task::yield_now().await;
    }
    busy.cancel();
    for task in live {
        task.await.unwrap();
    }
    let run = stored(&store).await;
    assert_eq!(run.state, checkpoint(COMMITS).state, "keys that left the checkpoint are gone");
    assert_eq!(run.step_outputs.keys().map(String::as_str).collect::<BTreeSet<_>>(), ["s0", "s1", "s2"].into());
}

/// Somebody may answer in the thread for as long as the question is open.
#[tokio::test]
async fn the_thread_of_an_agents_question_is_kept_while_it_is_open() {
    let store = MemoryStore::new();
    let writer = writer(&store, json!({})).await;
    let projection = projection(&writer);
    let asked = json!({"state._pending_question": {"question": "?"}, "state._slack_ask_context_ts": "1.2"});
    store.runs().patch("r", object(asked)).await.unwrap();
    projection.on_commit(&checkpoint(1), &[]).await.unwrap();
    let found = store.runs().find_waiting_by_state("_slack_ask_context_ts", &json!("1.2")).await.unwrap();
    assert_eq!(found.map(|run| run.id).as_deref(), Some("r"));

    store.runs().unset_state("r", &["_pending_question".to_owned()]).await.unwrap();
    projection.on_commit(&checkpoint(2), &[]).await.unwrap();
    assert_eq!(stored(&store).await.state, checkpoint(2).state);
}

#[tokio::test]
async fn an_edit_is_refused_after_a_takeover() {
    let store = MemoryStore::new();
    let writer = writer(&store, json!({})).await;
    let taken = |run: &mut Run| {
        store.runs().claim("r", "peer", std::time::Duration::from_secs(9), true).now_or_never().unwrap().unwrap();
        run.status = RunStatus::Failed;
    };
    assert!(matches!(writer.edit(taken).await, Err(Error::Conflict(_))));
    assert!(matches!(writer.edit(|_| {}).await, Err(Error::Conflict(_))));
    assert_eq!(stored(&store).await.status, RunStatus::Running);
}
