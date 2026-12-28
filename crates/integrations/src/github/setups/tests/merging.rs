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

fn env_of(need: &Need) -> Value {
    let job: Value = serde_norway::from_str(&need.files[0].content).unwrap();
    job["jobs"]["merge"]["steps"][0]["env"].clone()
}

fn fixes(answer: &str) -> Value {
    json!({"ci_workflow": "ci.yml", "after_merge_workflow": "deploy.yml", "merge_base_fixes": answer})
}

#[tokio::test]
async fn repairs_of_the_base_branch_are_merged_only_when_somebody_wants_that() {
    let world = World::on(with_workflows_app().await, true);
    world.repository(&[CI, MANIFEST, DEPLOY], false);
    let view = world.look(json!({})).await;
    let option = view.setups[2].options.iter().find(|view| view.option.key == "merge_base_fixes").unwrap();
    assert_eq!((&option.default, &option.value), (&json!("no"), &json!("no")));
    for (options, wanted) in
        [(json!({"ci_workflow": "ci.yml"}), ""), (fixes("no"), ""), (fixes("yes"), "carrier/fix-base-")]
    {
        let need = world.need("autobump", "merge_workflow", options).await;
        let env = env_of(&need);
        assert_eq!((&env["BASE_FIXES"], &env["AUTHOR"]), (&json!(wanted), &json!("dependabot[bot]")));
        assert_eq!(need.detail.contains("approved repairs of that branch"), !wanted.is_empty(), "{}", need.detail);
    }

    // A file that is there may lack either line, or both.
    let approved = (files::APPROVED, "100644", "x");
    let (starts, takes) = (r#"AFTER_MERGE: "deploy.yml""#, r#"BASE_FIXES: "carrier/fix-base-""#);
    for (text, lacks) in [
        (String::new(), vec![starts, takes]),
        (starts.to_owned(), vec![takes]),
        (takes.to_owned(), vec![starts]),
        (format!("{starts} {takes}"), vec![]),
    ] {
        world.repository(&[CI, DEPLOY, approved, (files::MERGE, "100644", &text)], false);
        let need = world.need("autobump", "merge_workflow", fixes("yes")).await;
        assert_eq!(need.status == NeedStatus::Done, lacks.is_empty(), "{}", need.detail);
        assert!(
            [starts, takes].iter().all(|line| need.detail.contains(line) == lacks.contains(line)),
            "{}",
            need.detail
        );
        assert_eq!(world.need("autobump", "merge_workflow", json!({})).await.status, NeedStatus::Done);
    }
}

/// Its branch is one people decide about, or one carrier updates by itself.
#[tokio::test]
async fn the_merge_workflow_of_a_fork_never_takes_repairs() {
    let world = World::on(with_workflows_app().await, true);
    world.fork(&[CI, DEPLOY], json!({}));
    let env = env_of(&world.need("forks", "fork_merge_workflow", fixes("yes")).await);
    assert_eq!((&env["BASE_FIXES"], &env["HEADS"]), (&json!(""), &json!("carrier/upstream-sync-")));
    let needs = &world.look(json!({})).await.setups[3].needs;
    assert!(needs.iter().any(|need| need.key == "reruns" && !need.required), "{needs:?}");
}

/// Asks the shipped script itself whose pull requests it may merge.
#[cfg(unix)]
#[test]
fn the_merge_workflow_takes_only_pull_requests_it_was_told_about() {
    let text = include_str!("../../../../packs/github/repository/dependabot-merge.yml");
    let file: Value = serde_norway::from_str(text).unwrap();
    let script = file["jobs"]["merge"]["steps"][0]["run"].as_str().unwrap();
    let start = script.find("is_ours() {").unwrap();
    let end = start + script[start..].find("\n}\n").unwrap() + 3;
    let ask =
        format!("set -euo pipefail\n{}if is_ours \"$1\" \"$2\"; then echo yes; else echo no; fi", &script[start..end]);

    const BOT: &str = "acme-carrier[bot]";
    const DEPENDABOT: &str = "dependabot[bot]";
    // Author and beginning of the branches, and whether repairs are merged.
    let (updates, both) = ((DEPENDABOT, "", ""), (DEPENDABOT, "", "carrier/fix-base-"));
    let fork = (BOT, "carrier/upstream-sync-", "");
    let (repair, sync) = ("carrier/fix-base-tip-1", "carrier/upstream-sync-abc");
    for ((of, heads, fixes), author, branch, wanted) in [
        (updates, DEPENDABOT, "dependabot/a", true),
        (updates, BOT, repair, false),
        (updates, BOT, sync, false),
        (updates, "ada", "dependabot/a", false),
        (both, DEPENDABOT, "dependabot/a", true),
        (both, BOT, repair, true),
        (both, "ada", repair, false),
        (both, "other[bot]", repair, false),
        (both, BOT, sync, false),
        (both, BOT, "carrier/anything", false),
        (fork, BOT, sync, true),
        (fork, BOT, repair, false),
        (fork, DEPENDABOT, "dependabot/a", false),
        (fork, "ada", sync, false),
        // Set by hand to everything carrier opens: a repair still needs its own word.
        ((BOT, "", ""), BOT, repair, false),
    ] {
        let env = [("CARRIER_BOT", BOT), ("AUTHOR", of), ("HEADS", heads), ("BASE_FIXES", fixes)];
        let asked = std::process::Command::new("bash").args(["-c", &ask, "bash", author, branch]).envs(env).output();
        let said = String::from_utf8(asked.unwrap().stdout).unwrap();
        assert_eq!(said.trim(), if wanted { "yes" } else { "no" }, "{env:?} {author} {branch}");
    }
}

/// What was chosen is in the file, also when it is proposed again later.
#[tokio::test]
async fn applying_it_again_does_not_drop_what_was_chosen() {
    let world = World::on(with_workflows_app().await, true);
    world.repository(&[CI, MANIFEST, DEPLOY], false);
    let apply = async |options: Value| {
        let selection = json!({"setups": ["autobump"], "targets": ["acme/api"], "options": options,
            "propose_changes": true});
        let selection: Selection = serde_json::from_value(selection).unwrap();
        world.service.apply_setups(&Caller::System, "github", &selection).await.unwrap();
        let trees = world.hub.api.bodies(&format!("POST {REPO}/git/trees")).await;
        let files = trees.last().unwrap()["tree"].as_array().unwrap().clone();
        let merge = files.iter().find(|file| file["path"] == files::MERGE).unwrap();
        let file: Value = serde_norway::from_str(merge["content"].as_str().unwrap()).unwrap();
        let env = &file["jobs"]["merge"]["steps"][0]["env"];
        json!([env["CI_WORKFLOW"], env["AFTER_MERGE"], env["BASE_FIXES"]])
    };
    let chosen = json!(["ci.yml", "deploy.yml", "carrier/fix-base-"]);
    assert_eq!(apply(fixes("yes")).await, chosen);
    assert_eq!(apply(json!({})).await, chosen);

    // A file that is there is never written again.
    let trees = world.hub.api.calls(&format!("POST {REPO}/git/trees")).await.len();
    let there = "AFTER_MERGE: \"deploy.yml\" BASE_FIXES: \"carrier/fix-base-\"";
    let approved = (files::APPROVED, "100644", "x");
    let dependabot = (files::DEPENDABOT, "100644", "x");
    world.repository(&[CI, DEPLOY, approved, dependabot, (files::MERGE, "100644", there)], false);
    let selection = json!({"setups": ["autobump"], "targets": ["acme/api"], "propose_changes": true});
    let selection: Selection = serde_json::from_value(selection).unwrap();
    world.service.apply_setups(&Caller::System, "github", &selection).await.unwrap();
    assert_eq!(world.hub.api.calls(&format!("POST {REPO}/git/trees")).await.len(), trees);
    let need = world.need("autobump", "merge_workflow", json!({})).await;
    assert!(need.status == NeedStatus::Done && need.detail.contains("repairs of main, too"), "{}", need.detail);
}

/// The form shows names, not keys.
#[test]
fn texts_name_options_as_the_form_does() {
    let setups: Value = serde_norway::from_str(SETUPS).unwrap();
    let options: Vec<&Value> =
        setups.as_array().unwrap().iter().filter_map(|setup| setup["options"].as_array()).flatten().collect();
    for asked in [files::CI, files::AFTER_MERGE, files::FORKS] {
        assert!(options.iter().any(|o| o["key"] == asked.key && o["name"] == asked.name), "{}", asked.key);
    }
}

/// What the first version shipped, with settings somebody made.
fn old_file() -> String {
    r#"
jobs:
  merge:
    steps:
      - env:
          CARRIER_BOT: "carrier-test[bot]"
          CI_WORKFLOW: "test.yml"
          BASE: "develop"
          BASE_FIXES: "carrier/fix-base-"
          AFTER_MERGE: "deploy.yml"
        run: |
          waits_for() { committed_at=1; }
"#
    .to_owned()
}

/// It goes on as before until somebody merges the new one.
#[tokio::test]
async fn a_merge_workflow_that_asks_for_no_commit_is_replaced_with_its_settings() {
    let world = World::on(with_workflows_app().await, true);
    let test = (".github/workflows/test.yml", "100644", "on: pull_request");
    let approved = (files::APPROVED, "100644", "x");
    let old = old_file();
    world.repository(&[CI, test, DEPLOY, approved, (files::MERGE, "100644", &old)], false);
    let need = world.need("autobump", "merge_workflow", json!({})).await;
    assert_eq!((need.status, need.files.len()), (NeedStatus::Carrier, 1), "{}", need.detail);
    assert!(need.detail.contains("of an earlier version") && need.detail.contains("compare"), "{}", need.detail);
    let env = env_of(&need);
    for (name, value) in [
        ("CARRIER_BOT", "carrier-test[bot]"),
        ("CI_WORKFLOW", "test.yml"),
        ("BASE", "develop"),
        ("BASE_FIXES", ""),
        ("AFTER_MERGE", "deploy.yml"),
    ] {
        assert_eq!(env[name], value, "{name}");
    }
    // Repairs are an option with a default, so carrier says that this changes.
    assert!(need.detail.contains("no longer merges repairs"), "{}", need.detail);
    // What somebody chooses now wins.
    let chosen = world.need("autobump", "merge_workflow", fixes("yes")).await;
    let env = env_of(&chosen);
    assert_eq!((&env["CI_WORKFLOW"], &env["BASE_FIXES"]), (&json!("ci.yml"), &json!("carrier/fix-base-")));
    assert!(!chosen.detail.contains("no longer"), "{}", chosen.detail);

    // The new one is fine, and so is one somebody wrote themselves.
    let new = need.files[0].content.clone();
    for text in [new.as_str(), "on: schedule"] {
        world.repository(&[CI, test, DEPLOY, approved, (files::MERGE, "100644", text)], false);
        let need = world.need("autobump", "merge_workflow", json!({})).await;
        assert_eq!(need.status, NeedStatus::Done, "{}", need.detail);
    }
}
