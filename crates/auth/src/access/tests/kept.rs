//! What carrier keeps for a user, under an id somebody else may have taken.

use carrier_core::model::Grant;

use super::*;
use GrantAccess::{Read, ReadWrite};
use GranteeType::{User, Workflow};

const ID: &str = "chat-work-ann";

pub fn kept() -> WorkflowDefinition {
    let steps = json!([{"id": "work", "type": "dynamic"}]);
    serde_json::from_value(json!({"id": ID, "name": "Chat work", "readonly": true, "steps": steps})).unwrap()
}

/// As somebody saved it before the id was reserved.
async fn taken(s: &Setup, extra: Value) {
    let mut fields =
        json!({"id": ID, "name": "Mine", "steps": runs("other"), "owner_id": "eve", "visibility": "private"});
    fields.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
    s.store.repository().put(&serde_json::from_value::<WorkflowDefinition>(fields).unwrap()).await.unwrap();
}

fn grant(id: &str, access: GrantAccess) -> Grant {
    serde_json::from_value(json!({"id": id, "grantee_type": "user", "grantee_id": id, "access": access})).unwrap()
}

#[tokio::test]
async fn nobody_else_can_take_or_open_what_is_kept() {
    let s = setup().await;
    for caller in [eve(), ann(), super_admin("root"), Caller::System] {
        let refused = s.workflows.create(&caller, kept_by_hand(), &UNSAID).await;
        assert_refused(refused, "422 The id 'chat-work-ann' is reserved");
    }
    s.workflows.keep_for(&ann(), kept()).await.unwrap();
    assert_refused(s.workflows.get(&eve(), ID).await, "404");
    assert_refused(s.workflows.create(&eve(), kept_by_hand(), &UNSAID).await, "409");
    for caller in [ann(), super_admin("root")] {
        assert_refused(s.workflows.create(&caller, kept_by_hand(), &UNSAID).await, "403");
        assert_refused(s.workflows.update(&caller, kept(), &scope(Visibility::Public)).await, "403");
        assert_refused(s.workflows.grant(&caller, ID, &to(User, "eve", Read)).await, "422");
        // Runs of a workflow that is gone are open to everybody.
        assert_refused(s.workflows.delete(&caller, ID).await, "403");
    }
}

fn kept_by_hand() -> WorkflowDefinition {
    WorkflowDefinition { readonly: false, ..kept() }
}

#[tokio::test]
async fn whoever_took_the_id_before_loses_it() {
    let public = json!({"visibility": "public"});
    let granted = json!({"grants": [grant("ann", ReadWrite), grant("bob", Read)]});
    let team = json!({"visibility": "team", "team_id": "blue"});
    // For a super admin nobody's workflow is out of reach.
    for caller in [ann(), super_admin("ann")] {
        for extra in [json!({}), public.clone(), granted.clone(), team.clone()] {
            let s = setup().await;
            taken(&s, extra.clone()).await;
            let theirs = s.workflows.keep_for(&caller, kept()).await.unwrap();
            let stored = s.workflows.get(&caller, ID).await.unwrap();
            assert_eq!((&stored.name, &stored.steps), (&kept().name, &kept().steps), "{extra}");
            assert_eq!(stored.ownership, theirs.ownership);
            assert_eq!(
                (stored.ownership.owner_id.as_deref(), stored.ownership.visibility, stored.ownership.grants.len()),
                (Some("ann"), Visibility::Private, 0),
                "{extra}"
            );
            for other in [eve(), bob()] {
                assert_refused(s.workflows.get(&other, ID).await, "404");
            }
        }
    }
}

#[tokio::test]
async fn what_was_granted_to_the_one_before_is_not_granted_to_it() {
    let s = setup().await;
    taken(&s, json!({})).await;
    s.sources.create(&bob(), source("s"), &scope(Visibility::Private)).await.unwrap();
    s.sources.grant(&bob(), "s", &to(Workflow, ID, Read)).await.unwrap();
    s.workflows.keep_for(&ann(), kept()).await.unwrap();
    assert!(s.sources.grants(&bob(), "s").await.unwrap().is_empty());
}

#[tokio::test]
async fn its_own_is_written_once_and_its_sharing_undone() {
    let s = setup().await;
    let first = s.workflows.keep_for(&ann(), kept()).await.unwrap();
    let again = s.workflows.keep_for(&ann(), kept()).await.unwrap();
    assert_eq!(again.updated_at.timestamp_millis(), first.updated_at.timestamp_millis());

    taken(&s, json!({"owner_id": "ann", "grants": [grant("eve", ReadWrite)], "enabled": false})).await;
    let mended = s.workflows.keep_for(&ann(), kept()).await.unwrap();
    assert!(mended.ownership.grants.is_empty() && mended.enabled);
    assert_refused(s.workflows.get(&eve(), ID).await, "404");
}
