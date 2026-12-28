//! What an integration ships belongs to its administrator, also where an
//! earlier version made it public.

use carrier_core::model::{Owned, Visibility};

use super::*;

const REVIEWER: &str = "hub-reviewer";

/// `[visibility, owner, ids of the workflows let in]`
fn sharing(item: &impl Owned) -> Value {
    let ownership = item.ownership();
    let grantees: Vec<&str> = ownership.grants.iter().map(|grant| grant.grantee_id.as_str()).collect();
    json!([ownership.visibility, ownership.owner_id, grantees])
}

impl Fixture {
    async fn shipped(&self, id: &str) -> AgentDefinition {
        self.world.store.repository::<AgentDefinition>().get(id).await.unwrap().unwrap()
    }

    /// Make a workflow and an agent public, as earlier versions installed them.
    async fn as_before(&self, workflow: &str, agent: &str) {
        let mut stored = self.workflow(workflow).await.unwrap();
        stored.ownership.visibility = Visibility::Public;
        self.world.store.repository().put(&stored).await.unwrap();
        self.published(agent).await;
    }

    async fn published(&self, agent: &str) {
        let mut stored = self.shipped(agent).await;
        stored.ownership.visibility = Visibility::Public;
        stored.ownership.grants.clear();
        self.world.store.repository().put(&stored).await.unwrap();
    }
}

/// Installed by an earlier version, and not started with this one yet.
async fn earlier() -> Fixture {
    let hub = fixture(true, true);
    hub.apply(&["watch"]).await.unwrap();
    hub.as_before("hub-watch", REVIEWER).await;
    hub
}

#[tokio::test]
async fn a_setup_belongs_to_who_applied_it() {
    let hub = fixture(true, true);
    hub.apply(&["watch"]).await.unwrap();
    assert_eq!(sharing(&hub.workflow("hub-watch").await.unwrap()), json!(["private", "eve", []]));
    assert_eq!(sharing(&hub.shipped(REVIEWER).await), json!(["private", "eve", []]));

    // The next administrator's workflow may use the agent, which stays with the first.
    let bob = user("bob", &[Permission::Write, Permission::SuperAdmin]);
    let selection = json!({"setups": ["repair"], "targets": ["acme/api"]});
    let selection: Selection = serde_json::from_value(selection).unwrap();
    hub.service.apply_setups(&bob, "hub", &selection).await.unwrap();
    assert_eq!(sharing(&hub.workflow("hub-watch").await.unwrap()), json!(["private", "eve", []]));
    assert_eq!(sharing(&hub.workflow("hub-repair").await.unwrap()), json!(["private", "bob", []]));
    assert_eq!(sharing(&hub.shipped(REVIEWER).await), json!(["private", "eve", ["hub-repair"]]));
    assert_eq!(sharing(&hub.shipped("hub-coder").await), json!(["private", "bob", []]));
}

#[tokio::test]
async fn what_was_installed_as_public_becomes_private_once() {
    let hub = earlier().await;
    assert!(hub.service.seed().await.is_empty());
    let watch = hub.workflow("hub-watch").await.unwrap();
    assert!(watch.enabled);
    assert_eq!(sharing(&watch), json!(["private", "eve", []]));
    assert_eq!(sharing(&hub.shipped(REVIEWER).await), json!(["private", "eve", []]));

    // Who publishes the agent now meant to.
    hub.published(REVIEWER).await;
    hub.service.seed().await;
    assert_eq!(sharing(&hub.shipped(REVIEWER).await), json!(["public", "eve", []]));
}

#[tokio::test]
async fn what_belongs_to_nobody_is_left_to_the_super_admins() {
    let hub = earlier().await;
    // Nor did earlier versions say where such an agent came from.
    let mut agent = hub.shipped(REVIEWER).await;
    (agent.ownership.owner_id, agent.managed_by) = (None, None);
    agent.name = "Renamed".into();
    hub.world.store.repository().put(&agent).await.unwrap();
    hub.service.seed().await;
    let agent = hub.shipped(REVIEWER).await;
    assert_eq!(sharing(&agent), json!(["private", null, ["hub-watch"]]));
    assert_eq!((agent.integration(), agent.name.as_str()), (Some("hub"), "Renamed"));
}

#[tokio::test]
async fn an_agent_other_workflows_use_stays_public_until_they_do_not() {
    let hub = earlier().await;
    let step = json!({"id": "a", "type": "work", "agent_id": REVIEWER});
    hub.world.save(json!({"id": "theirs", "owner_id": "ada", "steps": [step]})).await;
    hub.service.seed().await;
    assert_eq!(sharing(&hub.workflow("hub-watch").await.unwrap()), json!(["private", "eve", []]));
    assert_eq!(sharing(&hub.shipped(REVIEWER).await), json!(["public", "eve", []]));

    hub.world.store.repository::<WorkflowDefinition>().delete("theirs").await.unwrap();
    hub.service.seed().await;
    assert_eq!(sharing(&hub.shipped(REVIEWER).await), json!(["private", "eve", []]));
}

#[tokio::test]
async fn what_somebody_made_is_not_touched() {
    let hub = fixture(true, true);
    hub.agent(json!({"id": REVIEWER, "owner_id": "ada", "visibility": "public"})).await;
    hub.world.save(json!({"id": "hub-watch", "owner_id": "ada", "steps": [{"id": "a", "type": "work"}]})).await;
    hub.service.seed().await;
    assert_eq!(sharing(&hub.shipped(REVIEWER).await), json!(["public", "ada", []]));
    assert_eq!(sharing(&hub.workflow("hub-watch").await.unwrap()), json!(["public", "ada", []]));
}
