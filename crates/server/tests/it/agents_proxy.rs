//! The `carrier` program with a real acp-web-proxy.
//!
//! Needs `CARRIER_TEST_MONGO_URI`, `ACP_WEB_PROXY_DIR` (a built checkout) and
//! `node`:
//!
//! ```text
//! cargo test -p carrier-server --test it agents_ -- --ignored --nocapture
//! ```

use std::time::Duration;

use carrier_core::Value;
use reqwest::Method;

use crate::agents_world::{Machine, World};

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs MongoDB, node and a checkout of acp-web-proxy"]
async fn a_real_machine_works_through_a_restart_until_it_is_revoked() {
    World::with(|world| async move {
        let mut carrier = world.carrier("carrier", None);
        carrier.start().await;
        let mut machine = Machine::connect(&carrier, &world.directory.join("home"), "run").await;
        let credentials = std::fs::read_to_string(machine.home.join("credentials.json")).unwrap();
        assert!(credentials.contains("device_key_thumbprint"), "carrier did not take the device key");
        carrier.workflow("work", &machine.agent).await;

        let first = carrier.run("work", "chunks=2").await;
        let text = carrier.completed(&first).await.to_string();
        assert!(text.contains("c0c1") && !text.contains("c1c2"), "the agent did not get the request: {text}");

        // Carrier dies while the agent works; the next process takes both over.
        let second = carrier.run("work", "slow chunks=4").await;
        machine.works(2).await;
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(carrier.get(&format!("/workflows/runs/{second}")).await["status"], "running");
        carrier.kill().await;
        carrier.start().await;
        let done = carrier.completed(&second).await;
        assert!(done.to_string().contains("c0c1c2c3"), "{done}");

        carrier.call(Method::DELETE, &machine.path(), Value::Null).await;
        machine.reaches("revoked").await;
        machine.process.kill().await.unwrap();
        carrier.kill().await;
    })
    .await;
}
