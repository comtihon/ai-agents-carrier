use carrier_core::{json, Object, Value};
use carrier_graph::{Checkpoint, LostRace, StoreError, Tolerated};
use carrier_store::Store;
use futures::FutureExt;

use crate::{at_once, conformance};

conformance!(
    a_checkpoint_survives_the_round_trip,
    commits_compare_and_swap,
    concurrent_commits_have_one_winner,
    entries_are_kept_per_node,
    states_with_large_values_come_back,
);

fn state(value: Value) -> Object {
    value.as_object().unwrap().clone()
}

fn checkpoint(run_id: &str, seq: u64) -> Checkpoint {
    Checkpoint { seq, ..Checkpoint::at(run_id, Some("start"), state(json!({"seq": seq}))) }
}

async fn a_checkpoint_survives_the_round_trip(store: Store) {
    let checkpoints = store.checkpointer();
    let awkward = state(json!({
        "a.b": {"$set": 1, "": 2}, "$x": {"$oid": "y"}, "nul\0key": "\0",
        "u64": u64::MAX, "i64": i64::MIN, "int": 1, "float": 1.0, "tiny": 5e-324, "digits": 0.1 + 0.2,
        "date": "2026-01-01T00:00:00Z",
    }));
    let mut original = Checkpoint::at("r", Some("start"), awkward.clone());
    original.seq = 1;
    original.visits.insert("start.with.dots".into(), 3);
    let lost = [LostRace { fan_in: "in".into(), fan_out: "fan".into() }].into();
    original.tolerated.insert("failed.with.dots".into(), Tolerated { error: "boom".into(), lost });
    assert!(checkpoints.load("r").await.unwrap().is_none());
    checkpoints.commit(&original).await.unwrap();
    let loaded = checkpoints.load("r").await.unwrap().unwrap();
    assert_eq!(loaded, original);
    assert!(loaded.state["float"].is_f64() && loaded.state["int"].is_u64());
}

async fn commits_compare_and_swap(store: Store) {
    let checkpoints = store.checkpointer();
    let is_stale = |result: Result<(), StoreError>, stored: u64| match result {
        Err(StoreError::Stale { run_id, seq }) => run_id == "r" && seq == stored,
        _ => false,
    };
    assert!(is_stale(checkpoints.commit(&checkpoint("r", 2)).await, 0), "nothing stored yet");
    checkpoints.commit(&checkpoint("r", 1)).await.unwrap();
    assert!(is_stale(checkpoints.commit(&checkpoint("r", 1)).await, 1));
    checkpoints.commit(&checkpoint("r", 2)).await.unwrap();
    assert!(is_stale(checkpoints.commit(&checkpoint("r", 2)).await, 2));
    assert!(is_stale(checkpoints.commit(&checkpoint("r", 4)).await, 2));
    assert!(is_stale(checkpoints.commit(&checkpoint("r", 0)).await, 2));
    assert_eq!(checkpoints.load("r").await.unwrap().unwrap().seq, 2);
}

async fn concurrent_commits_have_one_winner(store: Store) {
    for seq in 1..=3 {
        let results = at_once(12, |_| {
            let checkpoints = store.checkpointer();
            async move { checkpoints.commit(&checkpoint("r", seq)).await }.boxed()
        })
        .await;
        assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1, "at {seq}");
        assert!(results.iter().filter_map(|r| r.as_ref().err()).all(|e| matches!(e, StoreError::Stale { .. })));
    }
}

async fn states_with_large_values_come_back(store: Store) {
    let (one, peer) = (store.checkpointer(), store.checkpointer());
    let large = |c: &str| json!({"text": c.repeat(500), "list": [1.0, 1]});
    let first = state(json!({"z": large("a"), "same": large("a"), "a": 1, "listed": ["x"], "none": null}));
    let at = |seq, state: &Object| Checkpoint { seq, ..Checkpoint::at("r", Some("n"), state.clone()) };
    one.save_entry("r", "n", &first).await.unwrap();
    one.commit(&at(1, &first)).await.unwrap();
    let mut second = first.clone();
    second.insert("z".into(), large("b"));
    // Another process, which does not know what is stored already.
    peer.commit(&at(2, &second)).await.unwrap();
    one.save_entry("other", "n", &first).await.unwrap();
    assert_eq!(one.load("r").await.unwrap().unwrap().state, second);
    let entry = one.load_entry("r", "n").await.unwrap().unwrap();
    assert_eq!(entry.keys().collect::<Vec<_>>(), first.keys().collect::<Vec<_>>());
    assert_eq!(entry, first);
    peer.delete("r").await.unwrap();
    assert_eq!(peer.load_entry("other", "n").await.unwrap(), Some(first));
}

async fn entries_are_kept_per_node(store: Store) {
    let checkpoints = store.checkpointer();
    checkpoints.commit(&checkpoint("r", 1)).await.unwrap();
    for (run, node, value) in [("r", "a.b", 1), ("r", "c", 2), ("r", "a.b", 3), ("r::c", "d", 4)] {
        checkpoints.save_entry(run, node, &state(json!({"v": value}))).await.unwrap();
    }
    assert_eq!(checkpoints.load_entry("r", "a.b").await.unwrap(), Some(state(json!({"v": 3}))));
    assert_eq!(checkpoints.load_entry("r", "c::d").await.unwrap(), None);
    checkpoints.delete("r").await.unwrap();
    assert!(checkpoints.load("r").await.unwrap().is_none());
    assert_eq!(checkpoints.load_entry("r", "c").await.unwrap(), None);
    assert!(checkpoints.load_entry("r::c", "d").await.unwrap().is_some());
    checkpoints.commit(&checkpoint("r", 1)).await.unwrap();
}
