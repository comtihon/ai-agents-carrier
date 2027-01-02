//! What is saved, stored and shown, against literal JSON.

use carrier_core::json;
use carrier_core::step::Step;
use carrier_core::Value;
use carrier_dynamic::record::{DynamicRecord, JobStatus};
use carrier_dynamic::DynamicConfig;

use crate::support::*;

fn problems(more: Value) -> Vec<String> {
    let step: Step = serde_json::from_value(step(more)).unwrap();
    DynamicConfig::parse(&step).err().unwrap_or_default()
}

#[test]
fn a_step_is_checked_when_it_is_saved() {
    let agent = |id: &str| json!({"agent_id": id});
    let cases = [
        (json!({"agent_pool": [agent("a"), agent("a")]}), "agent_pool lists"),
        (json!({"plan": []}), "plan is empty"),
        (json!({"agent_pool": [], "default_agent": false}), "agent_pool is empty"),
        (json!({"jobs": {"validation": {"min": 3, "max": 2}}}), "exceeds max"),
        (
            json!({"default_agent": false, "agent_pool": [{"agent_id": "a", "categories": ["execution"]}],
                   "jobs": {"validation": {"min": 1, "max": 2}}}),
            "no agent in the pool may fill validation jobs (jobs.validation.min is 1)",
        ),
        (json!({"plan": [code("a", &["b"]), code("b", &["a"])]}), "cycle"),
        (json!({"plan": [job("a", "validation", "coder", &[])]}), "may only fill"),
        (json!({"plan": [code("a", &[]), job("b", "execution", "ghost", &[])]}), "not in the pool"),
        (
            json!({"plan": [with(code("a", &[]), json!({"datasources": ["billing"]}))]}),
            "data source 'billing' is not enabled",
        ),
        (
            json!({"plan": [code("a", &[]), code("b", &[])], "jobs": {"execution": {"max": 1}}}),
            "too many execution jobs",
        ),
        (json!({"automation": "yolo"}), "automation"),
        (json!({"limits": {"max_parallel": 0}}), "limits.max_parallel"),
        (json!({"limits": {"token_budget": 0}}), "limits.token_budget: 0 is not a whole number of at least 1"),
        (json!({"limits": {"token_budget": -5}}), "limits.token_budget: -5"),
        (json!({"limits": {"token_budget": 1.5}}), "limits.token_budget: 1.5"),
        (json!({"limits": {"token_budget": "many"}}), "limits.token_budget: \"many\""),
        (json!({"limits": {"token_budget": ""}}), "limits.token_budget"),
        (json!({"limits": {"token_budget": true}}), "limits.token_budget: true"),
        (json!({"mcp_access": {"jira": {"tools": "x"}}}), "mcp_access.jira"),
    ];
    for (more, expected) in cases {
        let found = problems(more.clone()).join(" | ");
        assert!(found.starts_with("step 'orchestrator': ") && found.contains(expected), "{more}: {found}");
    }
    // The editor sends numbers as text; the old name of a limit still counts.
    assert_eq!(problems(json!({"limits": {"max_handbacks": "4", "max_parallel": "2"}})), Vec::<String>::new());
    assert_eq!(problems(json!({"agent_pool": []})), Vec::<String>::new());
    for limits in
        [json!({}), json!({"token_budget": null}), json!({"token_budget": 1}), json!({"token_budget": "500000"})]
    {
        assert_eq!(problems(json!({ "limits": limits })), Vec::<String>::new());
    }
}

/// As the previous implementation stored it.
#[test]
fn records_of_older_versions_are_read_and_keep_their_fields() {
    let stored = json!({
        "step_id": "s", "status": "waiting_approval", "replans": 0, "rearrangements": 1, "delegations": 2,
        "jobs": [{
            "id": "a", "category": "execution", "agent_id": "coder", "title": "", "prompt": "p", "depends_on": [],
            "owns": [], "datasources": [], "status": "failed", "created_by": "planner", "delegated_by": null,
            "awaiting": [], "notes": [], "pending_reason": null, "pending_answers": null, "pending_feedback": null,
            "resume_at": "2026-05-01T10:00:00+00:00", "limit_since": null, "limit_waits": 0,
            "attempts": [{
                "n": 1, "child_run_id": null, "status": "failed", "started_at": "2026-05-01T09:00:00Z",
                "finished_at": null, "reason": "initial", "feedback": null, "output": null, "error": "x",
                "questions": [],
            }],
        }],
        "decisions": [{
            "id": "d1", "kind": "handback", "summary": "s", "payload": {}, "created_at": "2026-05-01T09:00:00Z",
            "resolved": false, "approved": null, "reason": null,
        }],
        "situations": [{"kind": "change_request", "job_id": "qa", "detail": {"feedback": "no"}}],
        "events": [{"ts": "2026-05-01T09:00:00Z", "kind": "k", "job_id": null, "detail": "d"}],
        "finished": false, "summary": null, "error": null, "usage": {"total_tokens": 3}, "expanded": true,
    });
    let record: DynamicRecord = serde_json::from_value(stored.clone()).unwrap();
    assert_eq!((record.jobs[0].status, record.usage["total_tokens"]), (JobStatus::Failed, 3));
    let written = json!(record);
    for key in ["status", "rearrangements", "delegations", "usage", "expanded", "decisions", "events"] {
        assert_eq!(written[key], stored[key], "{key}");
    }
    let job = &written["jobs"][0];
    for (key, value) in stored["jobs"][0].as_object().unwrap() {
        assert!(job.get(key).is_some(), "{key} is gone: clients read it ({value})");
    }
}

#[tokio::test]
async fn a_job_is_told_where_and_how_to_work() {
    let world = World::new().await;
    let more = json!({
        "plan": [with(code("a", &[]), json!({"owns": ["src/**"]})), check("test", &["a"])],
        "repo": {"url": "https://git/x.git", "verify": ["make test"]},
        "shared_volume": {"mount_point": "/shared"},
        "github_repositories": ["o/r"],
        "github_fallback_app": "workflows",
        "mcp_access": {"jira": null},
    });
    let run = world.run(more).await;
    completed(&run);
    let task = world.workers.task("a", 1);
    let branch = format!("carrier/{}", &run.id[..8]);
    let workspace = &task.input["workspace"];
    assert_eq!(workspace["integration_branch"], branch);
    assert_eq!(workspace["job_branch"], format!("{branch}/a"));
    assert_eq!((&workspace["base_branch"], &workspace["verify"]), (&json!("main"), &json!(["make test"])));
    assert_eq!(workspace["output_dir"], "/shared/jobs/a/out");
    assert_eq!(
        task.input["job"],
        json!({"id": "a", "category": "execution", "title": "a", "attempt": 1, "owns": ["src/**"]})
    );
    assert_eq!((&task.input["request"], &task.input["task"]), (&json!("build A and B"), &json!("do a")));
    let config = &task.step.config;
    assert_eq!(config["github_repositories"], json!(["o/r"]));
    assert_eq!(config["github_fallback_app"], "workflows");
    assert_eq!(config["pvc_name"], format!("pvc-{}", &run.id[..12]));
    assert_eq!(config["success_criteria"], json!({"required": []}));
    assert_eq!(config["output_mapping"]["head_sha"], "head_sha");
    assert_eq!(world.workers.task("test", 1).step.config["success_criteria"], json!({"required": ["verdict"]}));
    assert_eq!((task.mcp_access.len(), task.workflow.id.as_str()), (1, "wf"));
    // It is a step the agents' own crate accepts.
    assert!(!carrier_agents::step::AgentConfig::of(&task.step).unwrap().github_read_only);
}

#[test]
fn whether_jobs_only_read_is_said_clearly_or_refused() {
    for unclear in [json!(null), json!("true"), json!([])] {
        assert!(!problems(json!({ "github_read_only": unclear })).is_empty(), "{unclear}");
    }
    assert_eq!(problems(json!({ "github_read_only": true })), Vec::<String>::new());
}

#[tokio::test]
async fn nothing_in_bypass_mode_mentions_asking_a_person() {
    let world = World::new().await;
    world.model.will(act("ask_human", "", "may I?"));
    world.model.will(act("ask_human", "", "may I?"));
    world.model.will(json!({"kind": "needs_human", "text": "Which licence?"}));
    let run = world.run(json!({"automation": "bypass"})).await;
    assert_eq!(record(&run).needs_human_question.as_deref(), Some("Which licence?"));
    let (system, user) = world.model.prompts.lock().unwrap()[0].clone();
    assert!(!system.contains("ask_human") && !user.contains("ask_human"));
    assert!(system.contains("needs_human") || user.contains("needs_human"));
    assert!(world.model.prompt(2).contains("Nobody answers in bypass mode"));

    let world = World::new().await;
    world.model.will(add(&[code("a", &[])]));
    world.model.will(finish());
    world.run(json!({})).await;
    let (system, user) = world.model.prompts.lock().unwrap()[0].clone();
    assert!((system + &user).contains("ask_human"));
}
