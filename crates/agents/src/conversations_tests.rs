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
            git: Arc::new(GitHub),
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

fn working() -> TalkPlace {
    TalkPlace {
        runner_id: "m".into(),
        acp_agent: Some("claude".into()),
        cwd: "/w/chat-1".into(),
        connection_id: Some("c1".into()),
        scope: "s1".into(),
        ..TalkPlace::default()
    }
}

fn on_m() -> Value {
    json!({"default_runtime": "runner", "protocol": "acp", "runner_id": "m"})
}

fn closed(asked: &std::sync::Mutex<Vec<Value>>) -> Vec<Value> {
    let asked = asked.lock().unwrap();
    asked.iter().filter(|m| m["method"] == "_proxy/close").map(|m| m["params"]["connection_id"].clone()).collect()
}

#[tokio::test]
async fn an_agent_is_ended_when_its_machine_is_here() {
    let bench = Bench::new().await;
    let conversations = conversations(&bench, on_m()).await;
    let rest = conversations.end(&json!(working())).await.unwrap().unwrap();
    assert_eq!(*bench.grants.revoked.lock().unwrap(), ["s1"], "not only once the machine is back");
    assert_eq!(directory(&rest), Some(("m", "/w/chat-1")));

    // The agent may be gone from carrier by then.
    bench.agents.delete("a").await.unwrap();
    let asked = bench.hub.set_obedient("m");
    assert_eq!(conversations.end(&rest).await.unwrap(), None);
    tokio::task::yield_now().await;
    assert_eq!(closed(&asked), ["c1"]);
    assert_eq!(bench.grants.revoked.lock().unwrap().len(), 1);

    bench.hub.set_here("m", false);
    bench.runners.delete("m").await.unwrap();
    assert_eq!(conversations.end(&json!(working())).await.unwrap(), None, "there is no such machine any more");
}

#[tokio::test(start_paused = true)]
async fn no_second_agent_starts_beside_one_that_may_still_work() {
    let bench = Bench::new().await;
    let conversations = conversations(&bench, on_m()).await;
    let Err(Error::Unavailable(why)) = conversations.open("1", "a", None, Some(&json!(working()))).await else {
        panic!("the machine confirmed nothing")
    };
    assert!(why.contains("has not ended"), "{why}");
}

/// The definition names another machine or agent now.
#[tokio::test(start_paused = true)]
async fn an_agent_at_another_place_is_ended_and_not_taken_up() {
    let mut elsewhere = working();
    elsewhere.runner_id = "old".into();
    let mut other = working();
    other.acp_agent = Some("codex".into());
    for place in [elsewhere, other] {
        let bench = Bench::new().await;
        let conversations = conversations(&bench, on_m()).await;
        let asked = bench.hub.set_obedient(&place.runner_id);
        assert!(conversations.resume("1", "a", &json!(place), 3).await.unwrap().is_none());
        tokio::task::yield_now().await;
        assert_eq!(
            (closed(&asked), bench.grants.revoked.lock().unwrap().clone()),
            (vec![json!("c1")], vec!["s1".into()])
        );

        // Neither machine lets an agent be reached here, and still the old one ends.
        assert!(conversations.open("1", "a", None, Some(&json!(place))).await.is_err());
        assert_eq!(closed(&asked).len(), 2);
        assert_eq!(bench.grants.revoked.lock().unwrap()[1], "s1");
    }
}

#[tokio::test]
async fn a_changed_definition_makes_a_running_agent_outdated() {
    let bench = Bench::new().await;
    let conversations = conversations(&bench, on_m()).await;
    let (agent, _) = conversations.agent("a").await.unwrap();
    let place = json!(TalkPlace { definition: fingerprint(&agent), ..working() });
    assert!(conversations.is_current("a", &place).await.unwrap());
    let mut moved = place.clone();
    moved["runner_id"] = "old".into();
    assert!(!conversations.is_current("a", &moved).await.unwrap());

    let mut agent = bench.agents.get("a").await.unwrap().unwrap();
    (agent.updated_at, agent.ownership.owner_id) = (Some(Utc::now()), Some("ben".into()));
    bench.agents.put(&agent).await.unwrap();
    assert!(conversations.is_current("a", &place).await.unwrap(), "it works as before");
    agent.agent_input.insert("blocked_commands".into(), json!(["gh"]));
    bench.agents.put(&agent).await.unwrap();
    assert!(!conversations.is_current("a", &place).await.unwrap());
}

#[tokio::test]
async fn an_agent_its_machine_does_not_know_any_more_has_ended() {
    for (refusal, is_gone) in [("unknown connection c1", true), ("connection c1 has ended", true), ("busy", false)] {
        let bench = Bench::new().await;
        let conversations = conversations(&bench, on_m()).await;
        bench.hub.set_answering("m", json!({"error": {"code": -32602, "message": refusal}}));
        assert_eq!(conversations.end(&json!(working())).await.unwrap().is_none(), is_gone, "{refusal}");
    }
}
