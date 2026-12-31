use carrier_core::model::{Run, RunStatus};
use carrier_core::ports::RunFilter;
use carrier_core::{json, Error, Value};

use super::world::{ended, signature, World, APPROVALS, SLACK, SLACK_TOKEN};

const ISSUE: &str = "sentry.io/api/0/organizations/acme/issues/4711/";
const PR: &str = "https://github.com/acme/backend/pull/512";
const TASK: &str = "Reproduce BACKEND-1A ...";

fn comments() -> String {
    format!("POST {ISSUE}comments/")
}

fn updates() -> String {
    format!("PUT {ISSUE}")
}

/// The run Sentry's webhook starts for a new issue.
async fn run(world: &World) -> Run {
    let frame =
        |function: &str, file: &str, line: u32| json!({ "function": function, "filename": file, "lineNo": line });
    let frames = [frame("handle", "app/api/invoices.py", 12), frame("invoice_total", "app/billing.py", 88)];
    let error = json!({ "type": "ZeroDivisionError", "value": "division by zero", "stacktrace": { "frames": frames } });
    let event = json!({
        "eventID": "e1", "entries": [{ "type": "exception", "data": { "values": [error] } }],
        "tags": [{ "key": "release", "value": "backend@1.42.0" }, { "key": "environment", "value": "production" }],
    });
    world.on(&format!("GET {ISSUE}events/latest/"), 200, event);
    world.on(&comments(), 201, json!({ "id": "c1" }));
    world.on(&updates(), 200, json!({ "id": "4711", "status": "resolved" }));
    world.says("reproduce Sentry issue BACKEND-1A", TASK);

    let issue = json!({
        "id": "4711", "shortId": "BACKEND-1A", "title": "ZeroDivisionError: division by zero",
        "culprit": "app.billing.invoice_total", "level": "error", "status": "unresolved",
        "project": { "id": "9", "slug": "backend" }, "permalink": "https://acme.sentry.io/issues/4711/",
    });
    let body = json!({ "action": "created", "data": { "issue": issue } });
    let signed = signature(&body.to_string());
    let headers = [("sentry-hook-signature", signed.as_str()), ("sentry-hook-resource", "issue"), ("request-id", "r")];
    let started = world.deliver("sentry/webhook", &headers, &body).await;
    assert_eq!(started["runs"], 1, "{started}");
    let filter = RunFilter { workflow_ids: Some(vec!["sentry-autofix".into()]), limit: 5, ..RunFilter::default() };
    let runs = world.api.app.services.run_store.list(&filter).await.unwrap().0;
    assert_eq!(runs.len(), 1);
    world.settled(&runs[0].id).await
}

async fn commented(world: &World) -> String {
    let comments = world.bodies(&comments()).await;
    assert_eq!(comments.len(), 1, "{comments:?}");
    comments[0]["text"].as_str().unwrap().to_owned()
}

#[tokio::test]
async fn an_approved_fix_is_linked_and_resolves_the_issue() {
    let world = World::new().await;
    let reply = json!({ "pr_url": PR, "summary": "Guard against empty invoices; regression test added." });
    world.agent("bugfixer", Ok(reply));
    let run = run(&world).await;
    ended(&run, RunStatus::WaitingApproval, &["stacktrace", "brief", "fix"], &["review", "link_pr"]);

    let excerpt = &run.state["excerpt"];
    let trace: Vec<&str> = excerpt["trace"].as_str().unwrap().lines().take(2).collect();
    assert_eq!(trace, ["ZeroDivisionError: division by zero", "  at invoice_total (app/billing.py:88)"]);
    assert_eq!(excerpt["release"], "backend@1.42.0");
    let prompts = world.prompts().await;
    assert!(prompts[0].contains("at invoice_total (app/billing.py:88)"), "{prompts:?}");
    let tasks = world.tasks();
    assert_eq!((tasks.len(), tasks[0].0.as_str()), (1, "bugfixer"));
    let (task, issue): (&Value, &Value) = (&tasks[0].1["task"], &tasks[0].1["issue"]);
    assert_eq!((task, &issue["short_id"], &issue["issue_id"]), (&json!(TASK), &json!("BACKEND-1A"), &json!("4711")));

    let asked = world.sent(SLACK).await;
    assert_eq!(
        (asked.len(), asked[0].headers["authorization"].to_str().unwrap()),
        (1, &*format!("Bearer {SLACK_TOKEN}"))
    );
    let (channel, text) = &world.posts().await[0];
    assert_eq!(channel, APPROVALS);
    let approve = format!("https://carrier.test/api/v1/callbacks/{}/approve", run.id);
    assert!(text.contains(PR) && text.contains(&approve), "{text}");
    assert!(world.sent(&updates()).await.is_empty(), "nothing is resolved before the review");

    let run = world.decide(&run, "approve", json!({})).await;
    ended(&run, RunStatus::Completed, &["review", "link_pr"], &["report_no_fix", "report_rejected"]);
    assert!(commented(&world).await.contains(PR));
    assert_eq!(world.bodies(&updates()).await, [json!({ "status": "resolvedInNextRelease" })]);
    assert_eq!(run.state["sentry_link"]["ok"], true, "{:?}", run.state["sentry_link"]);
    world.all_expected();
}

#[tokio::test]
async fn a_rejected_fix_is_reported_and_the_issue_stays_open() {
    let world = World::new().await;
    world.agent("bugfixer", Ok(json!({ "pr_url": PR, "summary": "Catch the exception." })));
    let run = run(&world).await;
    let run = world.decide(&run, "reject", json!({ "reason": "Hides the bug instead of fixing it" })).await;
    ended(&run, RunStatus::Rejected, &["report_rejected"], &["link_pr"]);
    assert!(commented(&world).await.contains("Hides the bug instead of fixing it"));
    assert!(world.sent(&updates()).await.is_empty());
}

#[tokio::test]
async fn an_agent_that_fails_is_reported_without_asking_anyone() {
    let world = World::new().await;
    world.agent("bugfixer", Err(Error::Unavailable("runner did not come online within 600s".into())));
    let run = run(&world).await;
    ended(&run, RunStatus::Completed, &["report_no_fix"], &["review", "link_pr"]);
    assert!(world.sent(SLACK).await.is_empty());
    assert!(commented(&world).await.contains("runner did not come online"));
    assert!(world.sent(&updates()).await.is_empty());
}
