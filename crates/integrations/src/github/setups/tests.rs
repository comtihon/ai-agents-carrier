use carrier_core::integrations::McpIntegration;
use carrier_core::model::{AgentDefinition, Caller, WorkflowDefinition};
use carrier_core::ports::{AccessPolicy, Repository};
use carrier_core::{json, Error, Value};
use carrier_store::Store;
use carrier_workflow::packs::setups::{Applied, Need, NeedStatus, Selection, SetupsView};
use carrier_workflow::packs::{Integration, IntegrationDeps, IntegrationWorkflows};
use carrier_workflow::StepRegistry;

use super::*;
use crate::github::fixture::{check, forked_from, pull, with, Files, Hub, REPO};
use crate::mcp::McpDeps;
use crate::testing::{clients, Secrets};

mod deployed;
#[cfg(unix)]
mod merge_script;
mod merging;
mod versions;

struct Everybody;

impl AccessPolicy for Everybody {
    fn can_see(&self, _: &Caller, _: &WorkflowDefinition) -> bool {
        true
    }

    fn can_manage_integration(&self, _: &Caller, _: &str) -> bool {
        true
    }
}

const BUILTIN: [&str; 3] = ["carrier-bug-spotter", "carrier-coder", "carrier-validator"];
const PULLS: &str = "POST /repos/acme/api/pulls";

struct World {
    hub: Hub,
    store: Store,
    service: IntegrationWorkflows,
}

impl World {
    async fn new() -> Self {
        Self::on(Hub::start().await, true)
    }

    fn on(hub: Hub, broker_enabled: bool) -> Self {
        let deps = McpDeps {
            http: clients().trusted,
            secrets: Arc::new(Secrets::default()),
            github: Some(hub.github.clone()),
        };
        let server = McpIntegration {
            auth: carrier_core::integrations::McpAuth::GithubApp,
            url: Some("https://mcp.example.com".into()),
            ..McpIntegration::new("github")
        };
        let support =
            GitHubSetups { github: hub.github.clone(), mcp: McpServers::new(vec![server], deps), broker_enabled };
        let pack = pack().unwrap();
        let integration = Integration {
            scopes: Arc::new(GitHubScopes(hub.github.clone())),
            offer: Some(offer(&pack, support).unwrap()),
            pack: Some(pack),
        };
        let store = Store::memory();
        let deps = IntegrationDeps {
            registry: Arc::new(StepRegistry::new()),
            workflows: store.repository(),
            agents: store.repository(),
            values: store.key_values(),
            access: Arc::new(Everybody),
        };
        granted(&hub, &[]);
        Self { service: IntegrationWorkflows::new(deps, vec![integration]), hub, store }
    }

    /// The default branch `main` of acme/api has `files`.
    fn repository(&self, files: Files<'_>, private: bool) {
        self.hub.diverged(files, files, files);
        self.hub
            .api
            .on(&format!("GET {REPO}"), 200, json!({"default_branch": "main", "private": private}))
            .on(&format!("GET {REPO}/git/ref/heads/main"), 200, json!({"object": {"sha": "tip"}}))
            .on(&format!("POST {REPO}/git/refs"), 201, json!({}))
            .on(PULLS, 201, json!({"number": 8, "html_url": "https://github.com/acme/api/pull/8"}));
    }

    async fn look(&self, options: Value) -> SetupsView {
        let scope = serde_json::from_value(json!({"targets": ["acme/api"], "options": options})).unwrap();
        self.service.setups(&Caller::System, "github", &scope).await.unwrap()
    }

    async fn need(&self, setup: &str, key: &str, options: Value) -> Need {
        let view = self.look(options).await;
        let setup = view.setups.into_iter().find(|s| s.key == setup).unwrap();
        setup.needs.into_iter().find(|n| n.key == key).unwrap()
    }

    async fn apply(&self, setups: &[&str], propose: bool) -> Result<Applied> {
        let selection = json!({"setups": setups, "targets": ["ACME/api"], "propose_changes": propose});
        let selection: Selection = serde_json::from_value(selection).unwrap();
        self.service.apply_setups(&Caller::System, "github", &selection).await
    }

    async fn rules(&self) -> Vec<Value> {
        json!(self.hub.github.policy().await.unwrap())["rules"].as_array().unwrap().clone()
    }

    async fn ids(&self) -> (Vec<String>, Vec<String>) {
        let agents: Arc<dyn Repository<AgentDefinition>> = self.store.repository();
        let workflows: Arc<dyn Repository<WorkflowDefinition>> = self.store.repository();
        let mut ids: (Vec<String>, Vec<String>) = (
            agents.list().await.unwrap().into_iter().map(|a| a.id).collect(),
            workflows.list().await.unwrap().into_iter().map(|w| w.id).collect(),
        );
        ids.0.sort_unstable();
        ids.1.sort_unstable();
        ids
    }
}

/// What installation 42 may do; everything but `missing`.
fn granted(hub: &Hub, missing: &[&str]) {
    let mut view = crate::github::fixture::installation();
    let granted = crate::github::manifest::APP_PERMISSIONS.iter().filter(|(name, _)| !missing.contains(name));
    view["permissions"] = granted.map(|(name, level)| ((*name).to_owned(), json!(level))).collect::<Object>().into();
    let token =
        json!({"token": "ghs_inst42", "expires_at": "2099-01-01T00:00:00Z", "permissions": view["permissions"]});
    hub.api.on("GET /app/installations/42", 200, view).on("POST /app/installations/42/access_tokens", 201, token);
}

fn names(rules: &[Value]) -> Vec<&str> {
    rules.iter().map(|rule| rule["name"].as_str().unwrap()).collect()
}

#[tokio::test]
async fn only_what_was_selected_is_installed() {
    let world = World::new().await;
    let before = world.look(json!({})).await;
    assert!(before.suggested && before.setups.iter().all(|s| !s.installed));
    assert_eq!(world.service.seed().await, Vec::<String>::new());
    // The built-in agents are there from the first git integration on; alone they do nothing.
    assert_eq!(world.ids().await, (BUILTIN.map(String::from).into(), vec![]));

    let applied = world.apply(&["review"], false).await.unwrap();
    let named: Vec<&str> = applied.agents.iter().map(|agent| agent.id.as_str()).collect();
    assert_eq!(named, ["carrier-validator", "carrier-bug-spotter"]);
    assert_eq!(
        world.ids().await,
        (BUILTIN.map(String::from).into(), vec!["github-review-pull-requests".to_owned()])
    );
    assert_eq!(applied.rules, ["carrier: review pull requests"]);
    let rules = world.rules().await;
    assert_eq!((rules.len(), &rules[0]["repos"]), (1, &json!(["acme/api"])));
    let after = world.look(json!({})).await;
    let installed: Vec<bool> = after.setups.iter().map(|s| s.installed).collect();
    assert_eq!((after.suggested, installed), (false, vec![true, false, false, false]));
    // Nothing in the repository was touched.
    assert!(world.hub.writes().await.is_empty());
}

#[tokio::test]
async fn updates_bring_the_fixes_along_and_a_second_time_changes_nothing() {
    let world = World::new().await;
    world.repository(&[("package.json", "100644", "{}")], false);
    world
        .hub
        .policy(json!({"rules": [{"name": "mine", "events": ["issues"], "action": "workflow", "workflow_id": "w"}]}))
        .await;
    let first = world.apply(&["autobump"], false).await.unwrap();
    assert_eq!(first.setups, ["autofix", "autobump"]);
    let ours = ["carrier: failed builds and conflicts", "carrier: dependency updates"];
    assert_eq!(first.rules, ours);
    let rules = world.rules().await;
    assert_eq!(names(&rules), ["mine", ours[0], ours[1]]);

    let again = world.apply(&["autobump"], false).await.unwrap();
    assert!(again.rules.is_empty());
    assert!(json!([again.agents, again.workflows]).to_string().matches("kept").count() == 3);
    assert_eq!(world.rules().await, rules);
}

#[tokio::test]
async fn what_people_changed_or_made_stays() {
    let world = World::new().await;
    world.apply(&["review"], false).await.unwrap();
    let mut policy = json!(world.hub.github.policy().await.unwrap());
    policy["rules"][0]["enabled"] = json!(false);
    policy["rules"][0]["name"] = json!("our reviews");
    policy["rules"][0]["repos"] = json!(["acme/web"]);
    world.hub.policy(policy).await;
    assert_eq!(world.apply(&["review"], false).await.unwrap().rules, ["our reviews"]);
    let rules = world.rules().await;
    assert_eq!((rules.len(), &rules[0]["enabled"]), (1, &json!(false)));
    assert_eq!(rules[0]["repos"], json!(["acme/web", "acme/api"]));

    // Renamed and changed: still ours, and not added again without the change.
    let mut policy = json!(world.hub.github.policy().await.unwrap());
    policy["rules"][0]["name"] = json!("reviews of the web team");
    policy["rules"][0]["labels"] = json!(["web"]);
    policy["rules"][0]["workflow_id"] = json!("our-copy");
    world.hub.policy(policy).await;
    assert!(world.apply(&["review"], false).await.unwrap().rules.is_empty());
    assert_eq!(names(&world.rules().await), ["reviews of the web team"]);
    assert!(world.look(json!({})).await.setups[0].installed);

    // Split up by repository: each copy covers its own.
    let mut policy = json!(world.hub.github.policy().await.unwrap());
    policy["rules"][0]["repos"] = json!(["acme/web"]);
    let copy = with(policy["rules"][0].clone(), json!({"name": "copy", "repos": ["acme/api"], "labels": []}));
    policy["rules"].as_array_mut().unwrap().push(copy);
    world.hub.policy(policy).await;
    assert!(world.apply(&["review"], false).await.unwrap().rules.is_empty());

    // A rule for something else under a name of ours stops it before anything is written.
    let world = World::new().await;
    let theirs =
        json!({"rules": [{"name": "carrier: review pull requests", "action": "workflow", "workflow_id": "w"}]});
    world.hub.policy(theirs).await;
    assert!(matches!(world.apply(&["review"], false).await, Err(Error::Conflict(_))));
    assert_eq!(world.ids().await, (vec![], vec![]));
}

#[tokio::test]
async fn nothing_is_installed_that_could_not_work() {
    let world = World::on(Hub::start().await, false);
    let refused = world.apply(&["review"], false).await.unwrap_err().to_string();
    assert!(refused.contains("MCP_BROKER_ENABLED"), "{refused}");

    let world = World::new().await;
    granted(&world.hub, &["pull_requests"]);
    let need = world.need("review", "permissions", json!({})).await;
    assert_eq!((need.status, need.required), (NeedStatus::User, true));
    assert!(need.detail.contains("pull_requests: write"), "{}", need.detail);
    assert!(matches!(world.apply(&["review"], false).await, Err(Error::Conflict(_))));

    for bad in [
        json!({"setups": ["review"]}),
        json!({"setups": ["x"], "targets": ["acme/api"]}),
        json!({"setups": ["review"], "targets": ["evil/api"]}),
        json!({"targets": ["acme/api"]}),
    ] {
        let selection: Selection = serde_json::from_value(bad.clone()).unwrap();
        let refused = world.service.apply_setups(&Caller::System, "github", &selection).await;
        assert!(matches!(refused, Err(Error::Invalid(_))), "{bad}");
    }
    assert_eq!((world.ids().await, world.rules().await.len()), ((vec![], vec![]), 0));
}

const CI: (&str, &str, &str) = (".github/workflows/ci.yml", "100644", "on: push");
const MANIFEST: (&str, &str, &str) = ("web/package.json", "100644", "{}");

/// A deployment with the App for workflow files.
async fn with_workflows_app() -> Hub {
    let hub = Hub::with_named_app(WORKFLOWS_APP).await;
    hub.second_app(json!({"contents": "write", "workflows": "write", "metadata": "read"}));
    hub
}

#[tokio::test]
async fn files_are_proposed_only_after_consent_and_never_pushed_to_the_default_branch() {
    let world = World::on(with_workflows_app().await, true);
    world.repository(&[CI, MANIFEST], true);
    let need = world.need("autobump", "merge_workflow", json!({})).await;
    assert_eq!((need.status, need.files.len()), (NeedStatus::Carrier, 2), "{}", need.detail);
    let merge = &need.files[0].content;
    for line in [
        r#"CARRIER_BOT: "carrier-test[bot]""#,
        r#"CI_WORKFLOW: "ci.yml""#,
        r#"BASE: "main""#,
        r#"- cron: "17 * * * *""#,
    ] {
        assert!(merge.contains(line), "{line}");
    }

    let applied = world.apply(&["autobump"], false).await.unwrap();
    assert!(applied.proposals.is_empty() && world.hub.writes().await.is_empty());

    let applied = world.apply(&["autobump"], true).await.unwrap();
    assert_eq!(applied.proposals[0].url.as_deref(), Some("https://github.com/acme/api/pull/8"));
    let writes = world.hub.writes().await;
    assert!(!writes.iter().any(|w| w.starts_with("PATCH") || w.starts_with("PUT")), "{writes:?}");
    let api = &world.hub.api;
    assert_eq!(api.bodies(&format!("POST {REPO}/git/refs")).await[0]["ref"], "refs/heads/carrier/setup-github-merged");
    let tree = &api.bodies(&format!("POST {REPO}/git/trees")).await[0]["tree"];
    let paths: Vec<&str> = tree.as_array().unwrap().iter().map(|f| f["path"].as_str().unwrap()).collect();
    assert_eq!(
        paths,
        [".github/dependabot.yml", ".github/workflows/dependabot-merge.yml", ".github/workflows/carrier-approved.yml"]
    );
    let opened = &api.bodies(PULLS).await[0];
    assert_eq!((&opened["base"], &opened["head"]), (&json!("main"), &json!("carrier/setup-github-merged")));
    // Only the App made for it commits workflow files; the main one opens the pull request.
    assert_eq!(world.hub.writers().await, ["ghs_inst43", "ghs_inst43", "ghs_inst43", "ghs_inst42"]);
}

#[tokio::test]
async fn an_open_proposal_is_not_opened_twice() {
    let world = World::on(with_workflows_app().await, true);
    world.repository(&[CI, MANIFEST], false);
    let ours = |repo: &str| {
        let head = json!({"ref": "carrier/setup-github-1", "sha": "s", "repo": {"full_name": repo}});
        with(
            pull(),
            json!({"number": 9, "head": head, "base": {"ref": "main"}, "html_url": "https://github.com/acme/api/pull/9"}),
        )
    };
    // Somebody's fork does not count.
    world.hub.pulls(&[ours("evil/api")]);
    assert_eq!(world.need("autobump", "dependabot", json!({})).await.status, NeedStatus::Carrier);
    world.hub.pulls(&[ours("acme/api")]);
    let need = world.need("autobump", "dependabot", json!({})).await;
    assert_eq!((need.status, need.link.as_deref()), (NeedStatus::User, Some("https://github.com/acme/api/pull/9")));
    let applied = world.apply(&["autobump"], true).await.unwrap();
    assert_eq!(applied.proposals[0].url.as_deref(), Some("https://github.com/acme/api/pull/9"));
    assert!(world.hub.writes().await.is_empty());
}

/// The main App may not touch workflow files, so somebody adds them by hand.
#[tokio::test]
async fn without_the_second_app_only_dependabot_is_proposed() {
    let world = World::new().await;
    world.repository(&[CI, MANIFEST], false);
    let need = world.need("autobump", "merge_workflow", json!({})).await;
    assert_eq!((need.status, need.files.len()), (NeedStatus::User, 2));
    let applied = world.apply(&["autobump"], true).await.unwrap();
    assert!(applied.proposals[0].url.is_some());
    let tree = &world.hub.api.bodies(&format!("POST {REPO}/git/trees")).await[0]["tree"];
    assert_eq!((tree.as_array().unwrap().len(), &tree[0]["path"]), (1, &json!(".github/dependabot.yml")));
    let open: Vec<&str> = applied.open_needs.iter().map(|n| n.key.as_str()).collect();
    assert!(open.contains(&"merge_workflow") && open.contains(&"workflows_app"), "{open:?}");
}

#[tokio::test]
async fn the_ci_workflow_is_asked_for_when_it_is_not_clear() {
    let world = World::on(with_workflows_app().await, true);
    let file = |path| (path, "100644", "on: push");
    world.repository(&[file(".github/workflows/build.yml"), file(".github/workflows/docs.yaml")], false);
    for options in [json!({}), json!({"ci_workflow": "ci.yml"}), json!({"ci_workflow": "x\"\nrun: evil"})] {
        let need = world.need("autobump", "merge_workflow", options).await;
        assert_eq!((need.status, need.files.len()), (NeedStatus::User, 0));
        assert!(need.detail.contains("build.yml, docs.yaml"), "{}", need.detail);
    }
    let need = world.need("autobump", "merge_workflow", json!({"ci_workflow": "build.yml"})).await;
    assert!(need.files[0].content.contains(r#"CI_WORKFLOW: "build.yml""#));
}

#[test]
fn the_shipped_dependabot_file_is_what_carrier_proposes() {
    let shipped: Value =
        serde_norway::from_str(include_str!("../../../packs/github/repository/dependabot.yml")).unwrap();
    let tree = |paths: &[&str]| {
        let entry = |path: &&str| {
            let entry = crate::github::sync::Entry { mode: "100644".into(), kind: "blob".into(), sha: "s".into() };
            ((*path).to_owned(), entry)
        };
        paths.iter().map(entry).collect()
    };
    let proposed = |paths: &[&str]| -> Value {
        serde_norway::from_str(&files::dependabot(&tree(paths)).unwrap().content).unwrap()
    };
    assert_eq!(proposed(&["package.json", ".github/workflows/ci.yml"]), shipped);

    let many = proposed(&[
        "a/Cargo.toml",
        "Cargo.toml",
        "py/pyproject.toml",
        "py/uv.lock",
        "node_modules/x/package.json",
        "a/b/c/d/go.mod",
    ]);
    let updates = many["updates"].as_array().unwrap();
    assert_eq!((updates.len(), &updates[0]["directories"]), (2, &json!(["/", "/a"])));
    assert_eq!((&updates[1]["package-ecosystem"], &updates[1]["directory"]), (&json!("uv"), &json!("/py")));
    for nothing in [&["README.md"][..], &["package.json", ".github/dependabot.yaml"]] {
        assert!(files::dependabot(&tree(nothing)).is_none());
    }
}

#[tokio::test]
async fn the_wizard_says_where_tickets_are_looked_up() {
    let world = World::new().await;
    world.repository(&[("a", "100644", "x")], true);
    let need = world.need("review", "researcher", json!({})).await;
    assert_eq!((need.status, need.required, need.target), (NeedStatus::Done, false, None));
    world.repository(&[("a", "100644", "x")], false);
    let need = world.need("review", "researcher", json!({})).await;
    assert_eq!(need.target.as_deref(), Some("acme/api"));
    assert!(need.detail.contains("no agent with the role researcher is asked"), "{}", need.detail);
    world.hub.policy(json!({"research_in_public_repos": ["acme/api"]})).await;
    let need = world.need("review", "researcher", json!({})).await;
    assert!(need.detail.contains("can be published"), "{}", need.detail);
    // Not known is not private.
    world.hub.policy(json!({})).await;
    world.hub.api.on(&format!("GET {REPO}"), 500, json!({}));
    let need = world.need("review", "researcher", json!({})).await;
    assert!(need.detail.contains("no agent with the role researcher is asked"), "{}", need.detail);
}

#[tokio::test]
async fn carrier_asks_for_the_permission_to_run_checks_again_but_does_not_insist() {
    let world = World::new().await;
    let need = world.need("autofix", "reruns", json!({})).await;
    assert_eq!((need.status, need.required), (NeedStatus::User, false));
    assert!(need.detail.contains("actions: write") && need.detail.contains("Without it"), "{}", need.detail);
    assert_eq!(need.target.as_deref(), Some("acme/api"));
    world.apply(&["autofix"], false).await.unwrap();

    let world = World::new().await;
    let mut view = crate::github::fixture::installation();
    view["permissions"] = json!({"actions": "write"});
    world.hub.api.on("GET /app/installations/42", 200, view);
    assert_eq!(world.need("autofix", "reruns", json!({})).await.status, NeedStatus::Done);
}

impl World {
    /// acme/api is a fork; its default branch `main` has `files` besides code.
    fn fork(&self, files: Files<'_>, view: Value) {
        self.hub.fork();
        self.hub.diverged(&[("a", "100644", "1")], &[("a", "100644", "2")], files);
        let fork = with(forked_from(2, "upstream/api"), json!({"private": false}));
        self.hub.api.on(&format!("GET {REPO}"), 200, with(fork, view)).on(
            &format!("GET {REPO}/git/ref/heads/main"),
            200,
            json!({"object": {"sha": "tip"}}),
        );
        self.hub.api.on(PULLS, 201, json!({"number": 8, "html_url": "https://github.com/acme/api/pull/8"}));
    }

    async fn apply_forks(&self, options: Value) -> Result<Applied> {
        let selection = json!({"setups": ["forks"], "options": options, "propose_changes": true});
        let selection: Selection = serde_json::from_value(selection).unwrap();
        self.service.apply_setups(&Caller::System, "github", &selection).await
    }
}

#[tokio::test]
async fn forks_are_found_and_the_wizard_says_who_merges() {
    let world = World::on(with_workflows_app().await, true);
    world.fork(&[CI], json!({}));
    let need = world.need("forks", "forks", json!({})).await;
    assert_eq!((need.status, need.target.as_deref()), (NeedStatus::Done, Some("acme/api")));
    assert!(need.detail.contains("upstream/api (main); it lacks 3 commits"), "{}", need.detail);
    assert!(need.detail.contains("never writes to this branch"), "{}", need.detail);
    // A branch carrier may write to needs no workflow that merges.
    let staging = json!({"fork_settings": {"acme/api": {"target": "staging"}}});
    let view = world.look(staging).await;
    let needs = &view.setups[3].needs;
    assert!(needs.iter().any(|need| need.detail.contains("carrier moves the branch")), "{needs:?}");
    assert!(!needs.iter().any(|need| need.key == "fork_merge_workflow"), "{needs:?}");
    // A squash would lose what was merged.
    world.fork(&[CI], json!({"allow_merge_commit": false}));
    let need = world.need("forks", "forks", json!({})).await;
    assert!(need.status == NeedStatus::User && need.detail.contains("Allow merge commits"), "{}", need.detail);
    // Unselected setups do not look for forks.
    assert!(!view.setups[1].needs.iter().any(|need| need.key == "forks"));
}

#[tokio::test]
async fn the_setup_for_forks_needs_no_repositories_and_proposes_its_merge_workflow() {
    let world = World::on(with_workflows_app().await, true);
    world.fork(&[CI], json!({}));
    let options = json!({"schedule": "30 2 * * *", "time_zone": "Europe/Berlin", "forks_mode": "only",
        "forks": ["ACME/api"]});
    let applied = world.apply_forks(options).await.unwrap();
    let ids = ["github-check-fork-update", "github-fix-pull-requests", "github-update-forks"].map(str::to_owned);
    assert_eq!((world.ids().await.1, applied.rules.len()), (ids.to_vec(), 0));
    let workflows: Arc<dyn Repository<WorkflowDefinition>> = world.store.repository();
    let steps = workflows.get("github-update-forks").await.unwrap().unwrap().steps;
    assert_eq!(
        (&steps[0].config["schedule"], &steps[0].config["timezone"]),
        (&json!("30 2 * * *"), &json!("Europe/Berlin"))
    );
    assert_eq!((&steps[1].config["mode"], &steps[1].config["repositories"]), (&json!("only"), &json!(["acme/api"])));

    assert_eq!(applied.proposals[0].url.as_deref(), Some("https://github.com/acme/api/pull/8"));
    let tree = &world.hub.api.bodies(&format!("POST {REPO}/git/trees")).await[0]["tree"];
    let paths: Vec<&str> = tree.as_array().unwrap().iter().map(|f| f["path"].as_str().unwrap()).collect();
    assert_eq!(paths, [".github/workflows/carrier-fork-merge.yml", ".github/workflows/carrier-approved.yml"]);
    let text = tree[0]["content"].as_str().unwrap();
    let file: Value = serde_norway::from_str(text).unwrap();
    let env = &file["jobs"]["merge"]["steps"][0]["env"];
    assert_eq!((&env["AUTHOR"], &env["CARRIER_BOT"]), (&json!("carrier-test[bot]"), &json!("carrier-test[bot]")));
    assert_eq!((&env["HEADS"], &env["BASE"]), (&json!("carrier/upstream-sync-"), &json!("main")));
    assert!(!text.contains("dependabot[bot]") && file["name"] == "Fork update merge", "{text}");
}

#[tokio::test]
async fn a_listed_repository_that_is_no_fork_stops_the_setup() {
    let world = World::new().await;
    world.fork(&[CI], json!({"fork": false}));
    for (options, why) in [
        (json!({"forks_mode": "only", "forks": ["acme/api"]}), "it is not a fork"),
        (json!({"forks_mode": "only"}), "List at least one fork"),
    ] {
        let refused = world.apply_forks(options).await;
        assert!(matches!(&refused, Err(Error::Conflict(text)) if text.contains(why)), "{why}: {refused:?}");
    }
    // By themselves such repositories are no problem.
    world.hub.api.on("GET /installation/repositories", 200, json!({"repositories": []}));
    let applied = world.apply_forks(json!({})).await.unwrap();
    assert!(applied.open_needs.iter().any(|need| need.detail.contains("on no fork yet")), "{:?}", applied.open_needs);
}
