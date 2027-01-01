//! What makes an approval worth something: it is about one commit, and the
//! agents that wrote the commit cannot give it.

use super::*;

/// Between the last look and the label. In a workflow of somebody's own as in
/// the shipped one.
#[tokio::test]
async fn a_push_or_a_new_base_branch_at_the_last_moment_is_not_approved() {
    let release = format!("DELETE {REPO}/issues/7/labels/carrier%2Dfixing");
    for workflow in broken_base::all_workflows() {
        // Somebody pushed: it passes QA again, and that head is approved.
        let world = World { workflow, ..World::new(green()).await };
        world.visit("validate", |_| answer(true, json!({"qa": qa("pass")})));
        let mut pr = pull();
        pr["head"]["sha"] = json!("late");
        world.hub.compared("tip", "late", 0);
        world.hub.checks("late", green());
        world.hub.commit("late", "Add something");
        world.hub.api.when(&release, &format!("GET {REPO}/pulls/7"), 200, pr);
        world.visit("validate", |_| answer(true, json!({"qa": qa("pass")})));
        world.run().await;
        assert_eq!(world.records().await, ["<!-- carrier:approved head=late base=staging -->"]);

        // Somebody chose another base branch: a person decides.
        let world = World { workflow, ..World::new(green()).await };
        world.visit("validate", |_| answer(true, json!({"qa": qa("pass")})));
        let mut pr = pull();
        pr["base"]["ref"] = json!("release");
        world.hub.api.when(&release, &format!("GET {REPO}/pulls/7"), 200, pr);
        world.run().await;
        assert!(world.records().await.is_empty());
        world.asked("the base branch is release now, not 'staging'").await;
    }
}

const READING: [&str; 6] = ["get_*", "list_*", "search_*", "*_read", "actions_get", "actions_list"];
const WRITING: [&str; 5] = ["push_files", "create_or_update_file", "delete_file", "upload_files", "merge_base_branch"];

/// `github` is an access level: exactly `tools`, and `contents` is all it may write.
fn grants(github: &Value, tools: &[&str], contents: &str, of: &str) {
    assert_eq!(github["tools"], json!(tools), "{of}");
    for (permission, level) in github["permissions"].as_object().unwrap() {
        let expected = if permission == "contents" { contents } else { "read" };
        assert_eq!(level, expected, "{of}: {permission}");
    }
    assert_eq!(github["permissions"]["contents"], contents, "{of}");
}

#[test]
fn coders_write_files_and_reviewers_nothing() {
    let coding = [&READING[..], &WRITING[..]].concat();
    for (text, tools, contents) in [
        (include_str!("../../packs/github/agents/github-coder.yaml"), &coding[..], "write"),
        (include_str!("../../packs/github/agents/github-reviewer.yaml"), &READING[..], "read"),
    ] {
        let agent: Value = serde_norway::from_str(text).unwrap();
        let github = &agent["addons"][0]["servers"]["github"];
        grants(github, tools, contents, agent["id"].as_str().unwrap_or_default());
    }
    for text in [
        EXAMPLE,
        include_str!("../../packs/github/review-pull-requests.yaml"),
        include_str!("../../packs/github/check-fork-update.yaml"),
    ] {
        let workflow: Value = serde_norway::from_str(text).unwrap();
        let steps = workflow["steps"].as_array().unwrap();
        let pools = steps.iter().filter_map(|step| Some((step, step["agent_pool"].as_array()?)));
        let entries: Vec<_> = pools.flat_map(|(step, pool)| pool.iter().map(move |entry| (step, entry))).collect();
        assert!(!entries.is_empty());
        for (step, entry) in entries {
            // An entry without a level of its own has that of the step.
            let github = &entry.get("mcp_access").unwrap_or(&step["mcp_access"])["github"];
            if entry["agent_id"] == "carrier-coder" {
                grants(github, &coding, "write", "coder");
            } else {
                // The older ones do without `actions_*`.
                let given = github["tools"].as_array().unwrap();
                assert!(given.iter().all(|tool| READING.contains(&tool.as_str().unwrap())), "{entry}");
                assert!(github["permissions"].as_object().unwrap().values().all(|level| level == "read"));
            }
        }
    }
}
