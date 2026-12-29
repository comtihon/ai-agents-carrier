//! What is counted of an agent's work.

use carrier_core::model::{Run, RunKind};
use carrier_core::ports::UsageKey;

use super::*;

async fn show(trial: &Trial, used: Value) {
    let live = json!({ "state._live_token_usage_s": used });
    trial.bench.desk.runs.patch("r", live.as_object().unwrap().clone()).await.unwrap();
}

#[tokio::test]
async fn every_attempt_is_counted_once_for_the_run_it_works_for() {
    let used = json!({"input_tokens": 100, "output_tokens": 5, "cache_read_tokens": 60, "total_tokens": 165});
    let judged = json!({"input_tokens": 10, "output_tokens": 1});
    let output = json!({"result": "ok", "token_usage": used, "meta_token_usage": judged});
    let died = || Err(Error::Upstream("agent died".into()));
    let trial = trial([finished(output), died(), died()]).await;
    let runs = &trial.bench.desk.runs;
    let mut root = Run::new("root", "w", "");
    root.started_by = Some("anna".into());
    root.workflow_definition = Some(json!({"visibility": "team", "team_id": "t"}));
    runs.create(&root).await.unwrap();
    runs.patch("r", json!({"kind": RunKind::Job, "parent_run_id": "root"}).as_object().unwrap().clone()).await.unwrap();

    let node = trial.node(json!({}));
    done(node.run(context(json!({}))).await);
    show(&trial, json!({"input_tokens": 7, "output_tokens": 1})).await;
    // The second failure used nothing new: what is shown is of the first.
    for _ in 0..2 {
        node.run(context(json!({}))).await.unwrap();
    }
    let records = std::mem::take(&mut *trial.bench.usage.0.lock().unwrap());
    let seen: Vec<_> = records
        .iter()
        .map(|r| (r.key.outcome.as_deref().unwrap(), r.count.input_tokens, r.count.output_tokens, r.count.runs))
        .collect();
    assert_eq!(seen, [("succeeded", 170, 6, 1), ("failed", 7, 1, 0), ("failed", 0, 0, 0)]);
    assert_eq!((records[0].count.count, records[0].count.cached_input_tokens), (1, 60));
    let key = &records[0].key;
    let text = |id: &Option<String>| id.clone().unwrap_or_default();
    let of = [&key.workflow_id, &key.agent_id, &key.runtime, &key.user_id, &key.team_id].map(text);
    assert_eq!(of, ["w", "a", "k8s", "anna", "t"]);
}

#[tokio::test]
async fn work_through_a_pool_names_the_machine_that_did_it() {
    let trial = trial([]).await;
    let member = json!({"default_runtime": "runner", "runner_id": "box", "protocol": "acp"});
    trial.bench.agents.insert(&agent_with("member", member)).await.unwrap();
    let agent = agent_with("a", json!({"default_runtime": "pool", "pool_id": "p", "protocol": "acp"}));
    let mut record = AgentTaskRecord::default();
    record.pool.member = Some("member".into());
    let mut key = UsageKey::default();
    trial.agents.place(&mut key, &agent, &record).await.unwrap();
    let text = |id: &Option<String>| id.clone().unwrap_or_default();
    let of = [&key.runtime, &key.pool_id, &key.member_id, &key.runner_id].map(text);
    assert_eq!(of, ["pool", "p", "member", "box"]);
}
