use std::collections::BTreeMap;
use std::sync::Arc;

use carrier_core::model::{Ownership, Permission, Visibility as Seen};
use carrier_core::ports::RunStore;
use carrier_core::{json, Error, Value};
use chrono::Utc;

use super::updates::NEW;
use super::*;
use crate::model::AgentLimit;
use crate::testing::user;

#[tokio::test]
async fn limits_of_an_agent_are_kept_until_they_reset() {
    let world = world();
    add(&world, json!({"id": "r"})).await;
    let now = Utc::now();
    let limit = |until, updated| AgentLimit { until, updated_at: Some(updated), ..AgentLimit::default() };
    for (limit, active) in [
        (limit(Some(now + chrono::TimeDelta::hours(1)), now), true),
        (limit(Some(now - chrono::TimeDelta::hours(1)), now), false),
        (limit(None, now), true),
        (limit(None, now - chrono::TimeDelta::hours(1)), false),
    ] {
        world.hub.set_limit("r", "claude", Some(limit)).await.unwrap();
        let runner = world.hub.runners.get("r").await.unwrap().unwrap();
        assert_eq!(RunnerHub::limit_of(&runner, "claude", now).is_some(), active);
    }
    world.hub.set_limit("r", "bad.name", Some(limit(None, now))).await.unwrap();
    world.hub.set_limit("r", "claude", None).await.unwrap();
    assert!(world.hub.runners.get("r").await.unwrap().unwrap().limits.is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_finished_run_leaves_nothing_on_the_machine() {
    let world = world();
    let runner = add(&world, json!({"id": "r"})).await;
    let mut machine = connect(&world, &runner, json!({})).await;
    let runs: Arc<dyn RunStore> = Arc::new(world.store.runs());
    let mut run = carrier_core::model::Run::new("run", "w", "");
    run.state.insert("_runner_workspace_b".into(), json!({"runner_id": "r", "dir": "/w/b"}));
    runs.create(&run).await.unwrap();
    for dir in ["/w/a", "/w/../x", "/w/kept"] {
        let place = carrier_core::model::RunnerWorkspace {
            step_id: "s".into(),
            runner_id: "r".into(),
            dir: dir.into(),
            recorded_at: Utc::now(),
        };
        runs.add_workspace("run", &place).await.unwrap();
    }
    let run = runs.get("run").await.unwrap().unwrap();
    let workspaces = RunnerWorkspaces::new(world.hub.clone(), runs.clone());
    let removing = tokio::spawn(async move { workspaces.remove(&run, true).await });
    // The agent in /w/a is still ending when the run is over.
    for (dir, answer) in [
        ("/w/a", json!({"removed": false, "reason": "in use"})),
        ("/w/a", json!({"removed": true})),
        ("/w/kept", json!({"removed": false, "reason": "disabled"})),
        ("/w/b", json!({"removed": false, "reason": "absent"})),
    ] {
        let ask = next(&mut machine).await;
        assert_eq!((&ask["method"], &ask["params"]["dir"]), (&json!("_proxy/remove_workspace"), &json!(dir)));
        say(&mut machine, json!({"id": ask["id"], "result": answer})).await;
    }
    assert_eq!(removing.await.unwrap(), 2);
    let run = runs.get("run").await.unwrap().unwrap();
    assert_eq!(run.runner_workspaces.iter().map(|w| w.dir.as_str()).collect::<Vec<_>>(), ["/w/../x", "/w/kept"]);
    assert!(run.state.get("_runner_workspace_b").is_none_or(Value::is_null));
}

#[tokio::test]
async fn only_the_owner_changes_a_machine() {
    let world = world();
    let owned = Ownership { visibility: Seen::Public, owner_id: Some("o".into()), ..Ownership::default() };
    let mut fields = json!(owned);
    fields.as_object_mut().unwrap().extend(
        json!({"id": "r", "name": "box", "secret_hash": "h", "agents": ["claude"]}).as_object().unwrap().clone(),
    );
    add(&world, fields).await;
    let (owner, other) = (user("o", &[Permission::Write]), user("x", &[Permission::Write]));
    let limits = BTreeMap::from([("claude".to_owned(), Some(2))]);
    let change =
        RunnerChange { name: Some(" new ".into()), agent_concurrency: Some(limits), proxy_auto_update: Some(false) };
    assert!(matches!(world.machines.change(&other, "r", &change).await, Err(Error::Forbidden(_))));
    assert!(matches!(
        world.machines.set_version(&other, None, None, Some(&["r".into()])).await,
        Err(Error::Forbidden(_))
    ));
    assert!(matches!(
        world.machines.set_version(&owner, Some("v1.0.0"), Some(NEW), None).await,
        Err(Error::Forbidden(_))
    ));
    assert!(matches!(world.machines.require_enroller(&owner), Err(Error::Forbidden(_))));
    let runner = world.machines.change(&owner, "r", &change).await.unwrap();
    assert_eq!((runner.name.as_str(), runner.agent_concurrency["claude"], runner.proxy_auto_update), ("new", 2, false));
    let shown = world.machines.present(&other, &runner).await.unwrap();
    assert_eq!(
        (shown.get("secret_hash"), &shown["online"], &shown["proxy"]["auto_update"]),
        (None, &json!(false), &json!(false))
    );
}
