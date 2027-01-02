//! `parallel-triage` and the `incident-war-room` it starts.

use carrier_core::model::{Run, RunStatus};
use carrier_core::{json, Value};

use super::world::{ended, World, APPROVALS};

const CATALOG: &str = "GET backstage.example.com/api/catalog/entities/by-name/component/default/checkout";
const BRIEF: &str = "Impact: card payments down. Checks: deploys since 09:00, PSP status, error logs.";

fn incident() -> Value {
    json!({
        "title": "Checkout returns 500 for all card payments", "service": "checkout",
        "description": "Error rate 92% on POST /pay since 09:12.",
        "url": "https://grafana.example.com/d/checkout", "started_at": "2026-12-16T09:12:00Z",
    })
}

async fn triage(world: &World, severity: &'static str, owner: Option<Value>) -> Run {
    let (status, body) = owner.map_or((404, json!({ "error": "NotFound" })), |entity| (200, entity));
    world.on(CATALOG, status, body);
    world.says("You rate production incidents", severity);
    world.says("You open an incident war room", BRIEF);
    world.delivered("parallel-triage", "x-webhook-signature", &incident()).await
}

fn payments() -> Option<Value> {
    let annotations = json!({ "slack.com/channel": "team-payments" });
    Some(
        json!({ "metadata": { "name": "checkout", "annotations": annotations }, "spec": { "owner": "team-payments" } }),
    )
}

/// Channel and text of what was posted, without the question for approval.
async fn posts(world: &World) -> Vec<(String, String)> {
    world.posts().await.into_iter().filter(|(channel, _)| channel != APPROVALS).collect()
}

#[tokio::test]
async fn a_severe_incident_opens_a_war_room_once_approved() {
    let world = World::new().await;
    let run = triage(&world, "High", payments()).await;
    ended(&run, RunStatus::WaitingApproval, &["classify", "extract", "owner_lookup", "triaged", "assemble"], &[]);
    let triage = json!({
        "severity": "high", "owner": { "team": "team-payments", "slack": "team-payments" },
        "title": incident()["title"], "service": "checkout", "url": incident()["url"],
        "started_at": incident()["started_at"],
    });
    assert_eq!(run.state["triage"], triage);
    let asked = world.posts().await;
    let approve = format!("Approve: https://carrier.test/api/v1/callbacks/{}/approve", run.id);
    assert!(asked.len() == 1 && asked[0].0 == APPROVALS && asked[0].1.contains(&approve), "{asked:?}");

    let run = world.decide(&run, "approve", json!({})).await;
    ended(&run, RunStatus::Completed, &["war_room", "summary"], &[]);
    let child = world.settled(run.state["war_room"]["child_run_id"].as_str().unwrap()).await;
    assert_eq!((child.graph_id.as_str(), child.status), ("incident-war-room", RunStatus::Completed));
    let request = &child.user_request;
    assert!(request.contains("Checkout returns 500") && request.contains("team-payments"), "{request}");
    let posts = posts(&world).await;
    assert!(posts.contains(&("C0WARROOM".into(), format!(":rotating_light: *War room open*\n{BRIEF}"))), "{posts:?}");
    let summary: Vec<&String> = posts.iter().filter(|(to, _)| to == "C0INCIDENTS").map(|(_, text)| text).collect();
    assert!(summary.len() == 1 && summary[0].contains("*high*") && summary[0].contains(&child.id), "{posts:?}");
    let prompts = world.prompts().await;
    assert!(prompts[0].contains("Checkout returns 500"), "{prompts:?}");
    world.all_expected();
}

#[tokio::test]
async fn a_rejected_escalation_is_only_summed_up() {
    let world = World::new().await;
    let run = triage(&world, "high", payments()).await;
    let run = world.decide(&run, "reject", json!({ "reason": "Already handled by payments on-call" })).await;
    ended(&run, RunStatus::Rejected, &["summary"], &["war_room"]);
    let posts = posts(&world).await;
    assert!(posts.len() == 1 && posts[0].0 == "C0INCIDENTS" && posts[0].1.contains("*high*"), "{posts:?}");
}

#[tokio::test]
async fn a_minor_incident_asks_nobody() {
    let world = World::new().await;
    let run = triage(&world, "low", payments()).await;
    ended(&run, RunStatus::Completed, &["summary"], &["confirm_escalation", "war_room"]);
    let posts = world.posts().await;
    assert!(posts.len() == 1 && posts[0].0 == "C0INCIDENTS" && posts[0].1.contains("*low*"), "{posts:?}");
}

#[tokio::test]
async fn a_model_that_is_down_does_not_stop_the_triage() {
    let world = World::new().await;
    world.on(CATALOG, 200, payments().unwrap());
    // No answer is prepared for the model.
    let run = world.delivered("parallel-triage", "x-webhook-signature", &incident()).await;
    ended(&run, RunStatus::Completed, &["summary"], &["classify", "confirm_escalation"]);
    assert_eq!(run.state["triage"]["severity"], "medium");
}

#[tokio::test]
async fn a_war_room_that_cannot_be_opened_is_in_the_summary() {
    let world = World::new().await;
    let run = triage(&world, "high", payments()).await;
    let gone = world.api.call("DELETE", "/api/v1/workflows/incident-war-room", None).await;
    assert!(gone.status.is_success(), "{}", gone.json());
    let run = world.decide(&run, "approve", json!({})).await;
    ended(&run, RunStatus::Completed, &["summary"], &["war_room"]);
    let posts = posts(&world).await;
    assert!(posts.len() == 1 && posts[0].1.contains("incident-war-room"), "{posts:?}");
}

#[tokio::test]
async fn an_unknown_service_and_a_vague_answer_do_not_stop_the_triage() {
    let world = World::new().await;
    let run = triage(&world, "Probably fine?", None).await;
    ended(&run, RunStatus::Completed, &["summary"], &["confirm_escalation"]);
    assert_eq!(run.state["triage"]["severity"], "medium");
    assert_eq!(run.state["triage"]["owner"], json!({ "team": "unassigned", "slack": "" }));
    let posts = world.posts().await;
    assert!(posts[0].1.contains("Owner: unassigned"), "{posts:?}");
}
