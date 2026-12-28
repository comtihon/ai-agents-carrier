//! What the wizard says about the workflow that merges approved updates.

use super::*;

const DEPLOY: (&str, &str, &str) = (".github/workflows/deploy.yml", "100644", "on: {push: , workflow_dispatch: }");

fn after(name: &str) -> Value {
    json!({"ci_workflow": "ci.yml", "after_merge_workflow": name})
}

/// GitHub starts nothing for a merge with the token of a workflow.
#[tokio::test]
async fn the_merge_starts_the_workflow_that_was_named() {
    let world = World::on(with_workflows_app().await, true);
    world.repository(&[CI, MANIFEST, DEPLOY], false);
    let merges_with = async |options| {
        let need = world.need("autobump", "merge_workflow", options).await;
        assert_eq!(need.status, NeedStatus::Carrier, "{}", need.detail);
        let job: Value = serde_norway::from_str(&need.files[0].content).unwrap();
        let job = &job["jobs"]["merge"];
        (job["permissions"]["actions"].clone(), job["steps"][0]["env"]["AFTER_MERGE"].clone(), need.detail)
    };
    let (actions, name, detail) = merges_with(json!({"ci_workflow": "ci.yml"})).await;
    assert_eq!((actions, name), (json!("read"), json!("")));
    assert!(detail.contains("GitHub starts no workflow for such a merge"), "{detail}");
    let (actions, name, detail) = merges_with(after("deploy.yml")).await;
    assert_eq!((actions, name), (json!("write"), json!("deploy.yml")));
    assert!(detail.contains("Then they start deploy.yml"), "{detail}");

    for (name, why) in [("nope.yml", "there is no workflow 'nope.yml'"), ("ci.yml", "the trigger workflow_dispatch")] {
        let need = world.need("autobump", "merge_workflow", after(name)).await;
        assert_eq!((need.status, need.files.len()), (NeedStatus::User, 0));
        assert!(need.detail.contains(why), "{}", need.detail);
    }
}

#[tokio::test]
async fn a_merge_workflow_that_is_there_has_to_start_the_named_one_too() {
    let world = World::on(with_workflows_app().await, true);
    let approved = (files::APPROVED, "100644", "x");
    for (text, status) in [("AFTER_MERGE: \"\"", NeedStatus::User), ("AFTER_MERGE: \"deploy.yml\"", NeedStatus::Done)] {
        world.repository(&[CI, DEPLOY, approved, (files::MERGE, "100644", text)], false);
        let need = world.need("autobump", "merge_workflow", after("deploy.yml")).await;
        assert_eq!(need.status, status, "{}", need.detail);
        let need = world.need("autobump", "merge_workflow", json!({})).await;
        assert_eq!(need.status, NeedStatus::Done, "{}", need.detail);
    }
}

#[tokio::test]
async fn the_wizard_says_when_the_checks_of_the_branch_fail_already() {
    let world = World::on(with_workflows_app().await, true);
    world.fork(&[CI], json!({}));
    let detail = async || world.need("forks", "fork_merge_workflow", json!({})).await.detail;
    // Checks that cannot be read, or are green, are no reason to say anything.
    assert!(!detail().await.contains("fail on"));
    world.hub.checks("tip", json!([check("build", "success"), check("e2e", "failure")]));
    let detail = detail().await;
    assert!(detail.contains("These checks fail on main now: e2e."), "{detail}");
    assert!(detail.contains("a person has to merge") && detail.contains("enable them under Actions"), "{detail}");
}

/// GitHub takes the workflow of a pull request from the branch it goes into.
#[tokio::test]
async fn a_protected_branch_gets_the_file_that_reports_approvals_as_well() {
    let world = World::on(with_workflows_app().await, true);
    world.fork(&[], json!({}));
    world.hub.files("defaulttip", &[CI]);
    let main = json!({"object": {"sha": "defaulttip"}});
    world.hub.api.on(&format!("GET {REPO}/git/ref/heads/main"), 200, main);
    world.hub.api.on(&format!("GET {REPO}/branches/staging"), 200, json!({"protected": true}));
    let options = json!({"fork_settings": {"acme/api": {"target": "staging"}}});
    let applied = world.apply_forks(options.clone()).await.unwrap();
    assert_eq!(applied.proposals.len(), 2, "{:?}", applied.proposals);
    let bases: Vec<Value> = world.hub.api.bodies(PULLS).await.iter().map(|pull| pull["base"].clone()).collect();
    assert_eq!(bases, ["main", "staging"]);
    let trees = world.hub.api.bodies(&format!("POST {REPO}/git/trees")).await;
    let paths = |tree: &Value| -> Vec<Value> {
        tree["tree"].as_array().unwrap().iter().map(|file| file["path"].clone()).collect()
    };
    assert_eq!(
        (paths(&trees[0]), paths(&trees[1])),
        (vec![json!(files::FORK_MERGE), json!(files::APPROVED)], vec![json!(files::APPROVED)])
    );

    world.hub.files("tip", &[(files::APPROVED, "100644", "x")]);
    let applied = world.apply_forks(options).await.unwrap();
    assert_eq!(applied.proposals.len(), 1, "{:?}", applied.proposals);
}

/// carrier asks in an issue about workflow files of upstream.
#[tokio::test]
async fn a_fork_without_issues_is_an_open_need() {
    let world = World::on(with_workflows_app().await, true);
    world.fork(&[CI], json!({"has_issues": false}));
    let need = world.need("forks", "forks", json!({})).await;
    assert_eq!((need.status, need.required), (NeedStatus::User, false));
    assert!(need.detail.contains("Switch issues on"), "{}", need.detail);
}
