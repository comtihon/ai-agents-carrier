//! A step that is run again and again until its agent is done, and what
//! survives when one of these executions is cut off.

use std::time::Duration;

use super::*;

/// Take what a step asks to be run again with.
fn asleep(outcome: Result<NodeOutcome, NodeError>) -> Option<Value> {
    match outcome {
        Ok(NodeOutcome::Again { scratch, .. }) => Some(scratch),
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn the_task_is_named_before_anything_starts() {
    let trial = trial([finished(json!({"result": "ok"}))]).await;
    let node = trial.bare_node(json!({}), json!({}));
    let scratch = asleep(node.run(context(json!({}))).await);
    let name = scratch.as_ref().unwrap()["task"].as_str().unwrap().to_owned();
    assert!(name.starts_with("r_s_") && trial.bench.records().await.is_empty() && trial.launches() == 0);
    // Whoever runs the step from here on starts that task.
    let taken_over = NodeContext { recovered: true, scratch, ..context(json!({})) };
    node.run(taken_over).await.unwrap();
    assert_eq!(trial.bench.records().await[0].id, name);
}

#[tokio::test]
async fn an_execution_that_was_cut_off_starts_no_second_agent() {
    // Ends in the middle of its launch: the record is written, nothing else.
    let trial = trial([finished(json!({"result": "ok"}))]).await;
    let node = trial.bare_node(json!({"output_mapping": {"result": "out"}}), json!({}));
    let scratch = asleep(node.run(context(json!({}))).await);
    let id = scratch.as_ref().unwrap()["task"].as_str().unwrap().to_owned();
    let begun = AgentTaskRecord { id: id.clone(), run_id: "r".into(), step_id: "s".into(), ..Default::default() };
    trial.bench.desk.tasks.insert(&begun).await.unwrap();
    let again = NodeContext { recovered: true, scratch: scratch.clone(), ..context(json!({})) };
    assert_eq!(done(node.run(again).await)["out"], "ok");
    assert_eq!(trial.runtime.tasks.lock().unwrap()[0].options["task_id"], id);
    // Cut off once more, before the engine heard of the result.
    let again = NodeContext { recovered: true, scratch, ..context(json!({})) };
    assert_eq!(done(node.run(again).await)["out"], "ok");
    assert_eq!((trial.bench.records().await.len(), trial.launches()), (1, 1));
}

#[tokio::test]
async fn a_retry_never_takes_an_old_result() {
    let trial = trial([finished(json!({"result": "old"})), finished(json!({"result": "new"}))]).await;
    let node = trial.bare_node(json!({"output_mapping": {"result": "out"}}), json!({}));
    let scratch = asleep(node.run(context(json!({}))).await);
    let first = NodeContext { scratch: scratch.clone(), ..context(json!({})) };
    assert_eq!(done(node.run(first).await)["out"], "old");
    // The step's own retry keeps the name of the task; same visit.
    let retried = NodeContext { attempt: 2, scratch, ..context(json!({})) };
    assert_eq!(done(node.run(retried).await)["out"], "new");
    let ids: Vec<String> = trial.bench.records().await.into_iter().map(|r| r.id).collect();
    assert_eq!(ids[1], format!("{}-2", ids[0]));
    // A retried run counts its visits anew and names a new task.
    let anew = asleep(node.run(context(json!({}))).await);
    assert_ne!(anew.unwrap()["task"], json!(ids[0]));
}

#[tokio::test]
async fn a_waiting_task_keeps_its_grants_and_its_attempt() {
    let again = || Ok(Launched::Again { after: Duration::from_secs(9) });
    let trial = trial([again(), again(), finished(json!({"result": "ok"}))]).await;
    let node = trial.bare_node(json!({}), json!({}));
    let mut ctx = NodeContext { scratch: asleep(node.run(context(json!({}))).await), ..context(json!({})) };
    for _ in 0..2 {
        let outcome = node.run(ctx).await;
        assert!(matches!(&outcome, Ok(NodeOutcome::Again { after, .. }) if after.as_secs() == 9), "{outcome:?}");
        assert!(trial.bench.grants.revoked.lock().unwrap().is_empty());
        ctx = NodeContext { scratch: asleep(outcome), ..context(json!({})) };
    }
    done(node.run(ctx).await);
    assert_eq!((trial.bench.records().await.len(), trial.bench.grants.revoked.lock().unwrap().len()), (1, 1));
}

#[tokio::test]
async fn a_queued_task_gives_up_its_place_when_the_quota_ends() {
    let again = Ok(Launched::Again { after: Duration::from_secs(2) });
    let trial = trial([again, exhausted()]).await;
    let node = trial.bare_node(json!({}), json!({"fail_on_quota": false}));
    let first = NodeContext { scratch: asleep(node.run(context(json!({}))).await), ..context(json!({})) };
    let scratch = asleep(node.run(first).await);
    let id = trial.bench.records().await[0].id.clone();
    let mut record = trial.bench.record(&id).await;
    record.slot = Some("agent:a".into());
    trial.bench.desk.tasks.put(&record).await.unwrap();
    let leases = trial.bench.store.leases();
    let ttl = Duration::from_secs(60);
    assert!(leases.acquire("agent:a", &id, 1, ttl, Utc::now()).await.unwrap());

    // Another run finds the account empty.
    trial.bench.desk.runs.create(&Run::new("r2", "w", "")).await.unwrap();
    let other = NodeContext { run_id: "r2".into(), ..context(json!({})) };
    trial.node(json!({})).run(other).await.unwrap();
    let parked = node.run(NodeContext { scratch, ..context(json!({})) }).await.unwrap();
    assert!(matches!(parked, NodeOutcome::Suspend { .. }), "{parked:?}");
    assert_eq!(leases.inspect("agent:a").await.unwrap(), (vec![], vec![]));
    assert_eq!(trial.launches(), 2);
}

#[tokio::test]
async fn an_agent_at_work_does_not_wait_for_quota() {
    let again = Ok(Launched::Again { after: Duration::from_secs(2) });
    let trial = trial([again, exhausted(), finished(json!({"result": "ok"}))]).await;
    let node = trial.bare_node(json!({}), json!({"fail_on_quota": false}));
    let first = NodeContext { scratch: asleep(node.run(context(json!({}))).await), ..context(json!({})) };
    let scratch = asleep(node.run(first).await);
    let mut record = trial.bench.records().await.remove(0);
    record.agent_url = Some("http://a".into());
    trial.bench.desk.tasks.put(&record).await.unwrap();
    trial.bench.desk.runs.create(&Run::new("r2", "w", "")).await.unwrap();
    let other = NodeContext { run_id: "r2".into(), ..context(json!({})) };
    trial.node(json!({})).run(other).await.unwrap();
    done(node.run(NodeContext { scratch, ..context(json!({})) }).await);
}

#[tokio::test]
async fn a_stopped_step_keeps_the_grants_of_its_agent() {
    let trial = trial([Err(Error::Upstream("the run was stopped".into())), finished(json!({"result": "ok"}))]).await;
    let node = trial.bare_node(json!({}), json!({}));
    let scratch = asleep(node.run(context(json!({}))).await);
    let stopped = NodeContext { scratch: scratch.clone(), ..context(json!({})) };
    stopped.cancel.cancel();
    assert!(node.run(stopped).await.is_err());
    assert!(trial.bench.grants.revoked.lock().unwrap().is_empty());
    assert!(!trial.bench.records().await[0].closed);
}

#[tokio::test]
async fn task_records_hold_no_secret_of_carrier() {
    carrier_net::mask::masker().add("agents-test-secret-value");
    let trial = trial([finished(json!({"result": "ok"}))]).await;
    trial.node(json!({})).run(context(json!({"request": "use agents-test-secret-value"}))).await.unwrap();
    let id = trial.bench.records().await[0].id.clone();
    let job = trial.bench.task(&id, "s", agent_with("a", json!({}))).await;
    let job = trial.bench.desk.assignment(job).unwrap();
    let said = json!({"type": "final", "content": {"result": "it is agents-test-secret-value"}});
    trial.bench.desk.update(&job, |record| record.outputs.push(said.clone())).await.unwrap();
    let stored = json!(trial.bench.record(&id).await).to_string();
    assert!(stored.contains("it is") && stored.contains("use ") && !stored.contains("agents-test-secret"), "{stored}");
}
