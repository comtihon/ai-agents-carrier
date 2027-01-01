use carrier_core::json;

use super::*;
use crate::model::AgentLimit;
use crate::runtimes::Runtimes;
use crate::setup::Registry;
use crate::step::Provisions;
use crate::testing::{agent_with, Bench, GitHub, Memory, Secrets};

async fn conversations(bench: &Bench, agent: Value) -> Conversations {
    let runner = json!({"id": "m", "name": "box", "secret_hash": "h", "agents": ["claude"], "default_agent": "claude"});
    bench.runners.insert(&serde_json::from_value(runner).unwrap()).await.unwrap();
    bench.agents.insert(&agent_with("a", agent)).await.unwrap();
    let executor = AgentExecutor {
        desk: bench.desk.clone(),
        agents: Arc::clone(&bench.agents),
        runners: Arc::clone(&bench.runners),
        hub: Arc::clone(&bench.hub),
        runtimes: Runtimes::new(Vec::new()),
        provisions: Provisions {
            registry: Arc::new(Registry::default()),
            secrets: Arc::new(Secrets(&[])),
            github: Arc::new(GitHub),
            memory: Arc::new(Memory),
        },
    };
    Conversations::new(executor, "https://carrier")
}

/// Both wait in the same queue as the steps of workflows.
#[tokio::test]
async fn a_turn_needs_the_machine_its_quota_and_a_slot() {
    let bench = Bench::new().await;
    let agent = json!({"default_runtime": "runner", "protocol": "acp", "runner_id": "m", "max_concurrency": 1});
    let conversations = conversations(&bench, agent).await;
    let now = Utc::now();
    let turn = |id, is_running| conversations.turn(id, "a", now, is_running);

    assert!(matches!(turn("1", false).await.unwrap(), Turn::Away));
    bench.hub.set_here("m", true);
    let Turn::Granted(mut first) = turn("1", false).await.unwrap() else { panic!() };
    assert!(matches!(turn("2", false).await.unwrap(), Turn::Queued));
    // One that runs already is not stopped by the limit.
    let Turn::Granted(mut running) = turn("3", true).await.unwrap() else { panic!() };
    running.release().await;
    first.release().await;
    let Turn::Granted(mut second) = turn("2", false).await.unwrap() else { panic!() };
    second.release().await;

    let limit = json!({"kind": "usage_limit", "message": "resets at 5", "updated_at": now});
    let limit: AgentLimit = serde_json::from_value(limit).unwrap();
    bench.hub.set_limit("m", "claude", Some(limit)).await.unwrap();
    let Turn::Exhausted(why) = turn("1", false).await.unwrap() else { panic!() };
    assert_eq!(why, "resets at 5");
}

#[tokio::test]
async fn an_agent_without_a_machine_of_its_own_has_no_conversations() {
    let bench = Bench::new().await;
    let conversations = conversations(&bench, json!({"default_runtime": "k8s", "protocol": "acp"})).await;
    assert!(matches!(conversations.turn("1", "a", Utc::now(), false).await, Err(Error::Invalid(_))));
    assert!(matches!(conversations.turn("1", "b", Utc::now(), false).await, Err(Error::NotFound(_))));
}

#[test]
fn the_chosen_model_replaces_every_other() {
    let input =
        json!({"model": "a", "acp_config_options": {"model": "b", "x": 1}, "claude_code_options": {"model": "c"}});
    let Value::Object(mut input) = input else { panic!() };
    choose_model(&mut input, "d");
    assert_eq!(Value::Object(input), json!({"model": "d", "acp_config_options": {"x": 1}, "claude_code_options": {}}));
}

#[test]
fn a_place_names_its_directory() {
    let place = TalkPlace { runner_id: "m".into(), cwd: "/w/chat-1".into(), ..TalkPlace::default() };
    assert_eq!(directory(&json!(place)), Some(("m", "/w/chat-1")));
    assert_eq!(directory(&Value::Null), None);
}
