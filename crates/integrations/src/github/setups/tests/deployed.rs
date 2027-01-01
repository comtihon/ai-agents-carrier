//! The App of the deployment (`GITHUB_APP_*`), and one the UI puts in its place.

use super::*;
use crate::github::fixture::KEY_VERSION;
use crate::github::GitHubDeployment;

const ALL: [&str; 4] =
    ["github-review-pull-requests", "github-fix-pull-requests", "github-update-forks", "github-check-fork-update"];

async fn deployed() -> Hub {
    let app = GitHubDeployment { app_id: "777".into(), kms_key_version: KEY_VERSION.into(), ..Default::default() };
    let hub = Hub::blank(app).await;
    hub.connect(42, "acme", &["acme/api"]).await;
    hub
}

#[tokio::test]
async fn the_app_of_the_deployment_brings_the_workflows_switched_off_and_nothing_else() {
    let hub = deployed().await;
    let mine = json!({"rules": [{"name": "dependabot", "events": ["check_run"], "pull_request": true,
        "action": "workflow", "workflow_id": "dependabot-fix"}]});
    hub.policy(mine).await;
    let world = World::on(hub, true);
    let rules = world.rules().await;
    assert_eq!(world.service.seed().await, ALL);
    assert!(world.service.seed().await.is_empty());
    let workflows: Arc<dyn Repository<WorkflowDefinition>> = world.store.repository();
    assert!(workflows.list().await.unwrap().iter().all(|w| !w.enabled && w.awaits_setup));
    assert_eq!((world.ids().await.0, world.rules().await), (BUILTIN.map(String::from).into(), rules));
    assert!(world.hub.writes().await.is_empty());
    let view = world.look(json!({})).await;
    assert!(view.suggested && view.setups.iter().all(|setup| !setup.installed));

    world.apply(&["review"], false).await.unwrap();
    let on: Vec<String> = workflows.list().await.unwrap().into_iter().filter(|w| w.enabled).map(|w| w.id).collect();
    assert_eq!(on, [ALL[0]]);
    assert_eq!(names(&world.rules().await), ["dependabot", "carrier: review pull requests"]);
}

#[tokio::test]
async fn an_app_of_the_ui_in_its_place_brings_nothing_until_it_is_removed() {
    let hub = deployed().await;
    hub.github.save(&hub.app(), None).await.unwrap();
    let world = World::on(hub, true);
    assert!(world.service.seed().await.is_empty());
    assert!(world.look(json!({})).await.suggested);
    world.hub.github.delete().await.unwrap();
    assert_eq!(world.service.seed().await, ALL);
}
