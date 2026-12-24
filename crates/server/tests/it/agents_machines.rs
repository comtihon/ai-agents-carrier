//! Several machines and several processes of carrier; see `agents_proxy` for
//! what these tests need.

use std::time::Duration;

use carrier_core::{json, Value};
use reqwest::Method;

use crate::agents_world::{Balancer, Machine, World};

const POOLED: &str = "shared-agent";

/// Which of `machines` got the next prompts, as the change of their counts.
fn counts(machines: &[Machine; 2]) -> [usize; 2] {
    [machines[0].prompts(), machines[1].prompts()]
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs MongoDB, node and a checkout of acp-web-proxy"]
async fn a_pool_of_two_machines_shares_the_work() {
    World::with(|world| async move {
        let mut carrier = world.carrier("carrier", None);
        carrier.start().await;
        let one = Machine::connect(&carrier, &world.directory.join("one"), "run").await;
        let two = Machine::connect(&carrier, &world.directory.join("two"), "run").await;
        let machines = [one, two];
        carrier.call(Method::POST, "/runtime-pools", json!({ "id": "desks", "name": "Desks" })).await;
        for machine in &machines {
            let member = json!({ "agent_id": machine.agent });
            carrier.call(Method::POST, "/runtime-pools/desks/members", member).await;
        }
        let agent =
            json!({ "id": POOLED, "name": "Shared", "protocol": "acp", "default_runtime": "pool", "pool_id": "desks" });
        carrier.call(Method::POST, "/agents", agent).await;
        carrier.workflow("work", POOLED).await;
        let step =
            |id: &str| json!({ "id": id, "type": "langgraph-agent", "agent_id": POOLED, "user_template": "chunks=1" });
        let steps = json!([step("a"), step("b"), step("c")]);
        carrier.call(Method::POST, "/workflows", json!({ "id": "long", "name": "Long", "steps": steps })).await;

        // In turn, and all steps of a run on one machine.
        for _ in 0..2 {
            let run = carrier.run("long", "x").await;
            carrier.completed(&run).await;
        }
        assert_eq!(counts(&machines), [3, 3]);

        // Whichever machine is asked first, the run ends on the one with quota.
        machines[0].spend(true);
        for _ in 0..2 {
            let run = carrier.run("work", "chunks=1").await;
            carrier.completed(&run).await;
        }
        assert_eq!(counts(&machines), [4, 5]);

        // Nobody has quota: the run waits and holds nothing.
        machines[1].spend(true);
        let run = carrier.run("work", "chunks=2").await;
        let path = format!("/workflows/runs/{run}");
        let waiting = carrier.until(&path, "waits for quota", |run| run["status"] == "waiting_quota").await;
        assert_eq!(waiting["pause"]["reason"], "usage_limit", "{waiting}");
        let slots = carrier.get("/agent-runtimes/concurrency").await;
        assert!(!slots.to_string().contains(&run), "a waiting run holds a slot: {slots}");

        // One of them has some again, and its owner says so.
        machines[1].spend(false);
        for lock in carrier.get("/quota-locks").await["locks"].as_array().unwrap() {
            carrier.call(Method::POST, "/quota-locks/resume", json!({ "key": lock["id"] })).await;
        }
        let done = carrier.completed(&run).await;
        assert!(done.to_string().contains("c0c1"), "{done}");
        carrier.stop().await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs MongoDB, node and a checkout of acp-web-proxy"]
async fn a_deployment_does_not_disturb_a_working_agent() {
    World::with(|world| async move {
        let mut carrier = world.carrier("carrier", None);
        carrier.start().await;
        let machine = Machine::connect(&carrier, &world.directory.join("home"), "run").await;
        carrier.workflow("work", &machine.agent).await;
        let run = carrier.run("work", "slow chunks=4").await;
        machine.works(1).await;
        carrier.stop().await;
        carrier.start().await;
        let done = carrier.completed(&run).await;
        assert!(done.to_string().contains("c0c1c2c3"), "{done}");
        assert_eq!(machine.prompts(), 1, "the agent was started again");
        carrier.stop().await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs MongoDB, node and a checkout of acp-web-proxy"]
async fn two_processes_share_a_machine_that_keeps_losing_its_connection() {
    World::with(|world| async move {
        let balancer = Balancer::new().await;
        let mut first = world.carrier("first", Some(&balancer.address));
        let mut second = world.carrier("second", Some(&balancer.address));
        balancer.point_at(&first);
        first.start().await;
        second.start().await;
        let machine = Machine::connect(&first, &world.directory.join("home"), "run").await;
        first.workflow("work", &machine.agent).await;

        // Started where the machine is not: it waits, and says for what.
        let run = second.run("work", "chunks=2").await;
        let explained = |run: &Value| run["intermediate_outputs"].to_string().contains("run one carrier replica");
        second.until(&format!("/workflows/runs/{run}"), "says what it waits for", explained).await;
        assert_eq!(
            second.get(&machine.path()).await["online"],
            true,
            "one process does not know of the other's machine"
        );
        balancer.point_at(&second);
        balancer.cut();
        let done = second.completed(&run).await;
        assert!(done.to_string().contains("c0c1"), "{done}");

        // Connections that end every second, now at one process, now at the other.
        balancer.point_at(&first);
        balancer.cut();
        let run = first.run("work", "slow chunks=4").await;
        machine.works(2).await;
        for turn in 0..6 {
            balancer.point_at(if turn % 2 == 0 { &second } else { &first });
            balancer.cut();
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        let done = first.completed(&run).await;
        assert!(done.to_string().contains("c0c1c2c3"), "{done}");
        assert_eq!(machine.prompts(), 2, "the agent was started again");

        // The one that is left does all the work.
        balancer.point_at(&second);
        first.stop().await;
        let run = second.run("work", "chunks=1").await;
        second.completed(&run).await;
        second.stop().await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs MongoDB, node and a checkout of acp-web-proxy"]
async fn a_supervised_machine_updates_itself_or_goes_back() {
    World::with(|world| async move {
        let mut carrier = world.carrier("carrier", None);
        carrier.start().await;
        let machine = Machine::connect(&carrier, &world.directory.join("home"), "supervise").await;
        let shown = carrier.get(&machine.path()).await;
        assert_eq!((&shown["updates"]["mode"], &shown["updates"]["supervised"]), (&json!("carrier"), &json!(true)));

        let update = async |sha: &str, state: &str| {
            let release = json!({ "ref": "v9.9.9", "sha": sha, "runner_ids": [machine.runner] });
            carrier.call(Method::PUT, "/acp/runners/proxy-version", release).await;
            let told = |runner: &Value| {
                let status = &runner["update_status"];
                status["sha"] == sha && status["state"] == state && runner["online"] == true
            };
            carrier.until(&machine.path(), state, told).await
        };
        let good = "a".repeat(40);
        machine.install_build(&good, None).await;
        let shown = update(&good, "done").await;
        assert_eq!((&shown["commit"], &shown["version"]), (&json!(good), &json!("9.9.9")), "{shown}");

        // Seems fine until it is to run.
        let bad = "b".repeat(40);
        let script = "if (!process.argv.includes('--version')) process.exit(1); console.log('9.9.9');";
        machine.install_build(&bad, Some(script)).await;
        let shown = update(&bad, "failed").await;
        assert!(shown["update_status"]["error"].as_str().unwrap().contains("rolled back"), "{shown}");
        assert_eq!(shown["commit"], good, "{shown}");

        carrier.workflow("work", &machine.agent).await;
        let run = carrier.run("work", "chunks=1").await;
        carrier.completed(&run).await;
        carrier.stop().await;
    })
    .await;
}
