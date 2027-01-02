use carrier_core::model::{Run, RunStatus};
use carrier_core::{json, Value};

use super::world::{ended, finished, World, GITHUB_TOKEN};

const JOBS: &str = "GET api.github.com/repos/acme/backend/actions/runs/9001/jobs";
const PR: &str = "https://github.com/acme/backend/pull/77";

/// What the example reads of GitHub's `workflow_run` event.
fn event(action: &str, conclusion: Value, branch: &str) -> Value {
    json!({
        "action": action,
        "workflow_run": {
            "id": 9001, "name": "CI", "conclusion": conclusion, "head_branch": branch, "head_sha": "5f1c0de",
            "html_url": "https://github.com/acme/backend/actions/runs/9001",
        },
        "repository": { "name": "backend", "full_name": "acme/backend", "owner": { "login": "acme" } },
    })
}

async fn run(world: &World, event: &Value) -> Run {
    let step = |name: &str, conclusion: &str| json!({ "name": name, "conclusion": conclusion });
    let job = |name: &str, conclusion: &str, steps: Value| {
        let url = format!("https://github.com/j/{name}");
        json!({ "name": name, "conclusion": conclusion, "html_url": url, "steps": steps })
    };
    let jobs = [
        job("lint", "success", json!([step("ruff", "success")])),
        job("unit-tests", "failure", json!([step("checkout", "success"), step("pytest", "failure")])),
        job("docker", "skipped", json!([])),
    ];
    world.on(JOBS, 200, json!({ "total_count": 3, "jobs": jobs }));
    world.delivered("failed-build-fix", "x-hub-signature-256", event).await
}

#[tokio::test]
async fn a_failed_build_gets_a_pull_request_and_a_message() {
    let world = World::new().await;
    world.agent("build-fixer", Ok(json!({ "pr_url": PR, "root_cause": "test_invoice relied on dict order" })));
    let run = run(&world, &event("completed", json!("failure"), "main")).await;
    ended(&run, RunStatus::Completed, &["failed_jobs", "task", "fix", "announce_fix"], &["announce_no_fix"]);

    let asked = world.sent(JOBS).await;
    assert_eq!(
        (asked.len(), asked[0].headers["authorization"].to_str().unwrap()),
        (1, &*format!("Bearer {GITHUB_TOKEN}"))
    );
    let failed =
        json!([{ "name": "unit-tests", "url": "https://github.com/j/unit-tests", "failed_steps": ["pytest"] }]);
    assert_eq!(run.state["failed_jobs"], failed);
    let tasks = world.tasks();
    assert_eq!((tasks.len(), tasks[0].0.as_str()), (1, "build-fixer"));
    assert_eq!(tasks[0].1["failed_jobs"], failed);
    let task = tasks[0].1["task"].as_str().unwrap();
    assert!(task.contains("unit-tests (failed steps: pytest)") && task.contains("5f1c0de"), "{task}");
    let posts = world.posts().await;
    assert_eq!((posts.len(), posts[0].0.as_str()), (1, "C0CIBUILDS"));
    assert!(posts[0].1.contains(PR) && posts[0].1.contains("dict order"), "{posts:?}");
    world.all_expected();
}

#[tokio::test]
async fn jobs_that_cannot_be_read_do_not_stop_the_fix() {
    let world = World::new().await;
    world.on(JOBS, 403, json!({ "message": "API rate limit exceeded" }));
    world.agent("build-fixer", Ok(json!({ "pr_url": PR, "root_cause": "a race" })));
    let run = run(&world, &event("completed", json!("failure"), "main")).await;
    ended(&run, RunStatus::Completed, &["task", "fix", "announce_fix"], &["failed_jobs"]);
    let tasks = world.tasks();
    assert!(tasks[0].1["task"].as_str().unwrap().contains("could not be read"), "{tasks:?}");
}

#[tokio::test]
async fn other_builds_end_quietly() {
    for event in [
        event("completed", json!("success"), "main"),
        event("completed", json!("failure"), "feature/x"),
        event("requested", json!(null), "main"),
    ] {
        let world = World::new().await;
        let run = run(&world, &event).await;
        assert_eq!(run.status, RunStatus::Completed, "{event}");
        let done = finished(&run);
        assert!(done.iter().all(|step| ["trigger", "only_failures"].contains(step)), "{done:?}");
        assert!(world.sent("").await.is_empty() && world.tasks().is_empty(), "{event}");
    }
}

#[tokio::test]
async fn an_agent_that_gives_up_is_quoted() {
    let world = World::new().await;
    world.agent("build-fixer", Ok(json!({ "root_cause": "Flaky: the package registry timed out; re-run the job." })));
    let run = run(&world, &event("completed", json!("failure"), "main")).await;
    ended(&run, RunStatus::Completed, &["announce_no_fix"], &["announce_fix"]);
    let posts = world.posts().await;
    assert!(posts[0].1.contains("did not open a fix") && posts[0].1.contains("registry timed out"), "{posts:?}");
}
