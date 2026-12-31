use carrier_core::model::{Run, RunStatus};
use carrier_core::{json, Value};

use super::world::{ended, World};

const PR: &str = "https://github.com/acme/backend/pull/301";

async fn run(world: &World, issues: Value) -> Run {
    world.tool("jira_search", json!({ "total": issues.as_array().unwrap().len(), "issues": issues }));
    for tool in ["jira_transition_issue", "jira_add_comment"] {
        world.tool(tool, json!({ "success": true }));
    }
    world.scheduled("jira-ticket-to-pr", "2026-12-16T09:15:00+00:00").await
}

fn tickets() -> Value {
    json!([
        { "key": "APP-42", "summary": "Export invoices as CSV", "labels": ["ai"],
          "description": "Add a CSV export button to the invoice list." },
        { "key": "APP-43", "summary": "Later ticket", "description": "" },
    ])
}

#[tokio::test]
async fn the_oldest_ticket_is_claimed_implemented_and_moved_to_review() {
    let world = World::new().await;
    world.agent("implementer", Ok(json!({ "pr_url": PR, "summary": "CSV export with tests." })));
    let run = run(&world, tickets()).await;
    let steps = ["search", "pick", "claim", "task", "implement", "comment_pr", "to_review"];
    ended(&run, RunStatus::Completed, &steps, &["comment_blocked", "back_to_todo"]);

    let search = &world.arguments("jira_search").await[0];
    assert!(search["jql"].as_str().unwrap().contains(r#"status = "Ready for AI""#), "{search}");
    let moved = [
        json!({ "issue_key": "APP-42", "transition_id": "21", "comment": "Carrier picked this up." }),
        json!({ "issue_key": "APP-42", "transition_id": "31" }),
    ];
    assert_eq!(world.arguments("jira_transition_issue").await, moved);
    let comments = world.arguments("jira_add_comment").await;
    assert_eq!((comments.len(), &comments[0]["issue_key"]), (1, &json!("APP-42")));
    assert!(comments[0]["comment"].as_str().unwrap().contains(PR), "{comments:?}");
    let tasks = world.tasks();
    assert_eq!((tasks.len(), tasks[0].0.as_str()), (1, "implementer"));
    assert_eq!(tasks[0].1["ticket"]["key"], "APP-42");
    let task = tasks[0].1["task"].as_str().unwrap();
    assert!(task.contains("Export invoices as CSV") && task.contains("Add a CSV export button"), "{task}");
    world.all_expected();
}

#[tokio::test]
async fn without_tickets_nothing_is_touched() {
    let world = World::new().await;
    let run = run(&world, json!([])).await;
    ended(&run, RunStatus::Completed, &["search", "pick"], &["claim", "implement"]);
    assert_eq!(run.state["ticket"], json!({ "found": false }));
    assert!(world.tasks().is_empty());
    for tool in ["jira_transition_issue", "jira_add_comment"] {
        assert!(world.arguments(tool).await.is_empty(), "{tool}");
    }
}

#[tokio::test]
async fn a_ticket_the_agent_cannot_do_goes_back_with_the_reason() {
    let world = World::new().await;
    world.agent("implementer", Ok(json!({ "summary": "Which CSV columns? The ticket does not say." })));
    let run = run(&world, tickets()).await;
    ended(&run, RunStatus::Completed, &["comment_blocked", "back_to_todo"], &["to_review"]);
    let comments = world.arguments("jira_add_comment").await;
    assert!(comments[0]["comment"].as_str().unwrap().contains("Which CSV columns?"), "{comments:?}");
    let moved = world.arguments("jira_transition_issue").await;
    assert_eq!(moved.last(), Some(&json!({ "issue_key": "APP-42", "transition_id": "11" })));
}
