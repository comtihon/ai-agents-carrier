//! Two changes at the same moment.

use std::sync::Mutex;

use async_trait::async_trait;
use carrier_core::ports::Versioned;
use carrier_core::Object;
use futures::future::BoxFuture;

use super::kept::kept;
use super::*;
use GrantAccess::{Read, ReadWrite};
use GranteeType::User;

type Rival = BoxFuture<'static, ()>;

/// A repository in which somebody else is faster: before each of the next
/// writes one of `rivals` runs to its end.
struct Contested<T> {
    stored: Arc<dyn Repository<T>>,
    rivals: Mutex<Vec<Rival>>,
}

impl<T: Document> Contested<T> {
    async fn overtake(&self) {
        let rival = self.rivals.lock().unwrap().pop();
        if let Some(rival) = rival {
            rival.await;
        }
    }
}

#[async_trait]
impl<T: Document> Repository<T> for Contested<T> {
    async fn get(&self, id: &str) -> Result<Option<T>> {
        self.stored.get(id).await
    }
    async fn list(&self) -> Result<Vec<T>> {
        self.stored.list().await
    }
    async fn find(&self, filter: Object) -> Result<Vec<T>> {
        self.stored.find(filter).await
    }
    async fn insert(&self, item: &T) -> Result<()> {
        self.overtake().await;
        self.stored.insert(item).await
    }
    async fn put(&self, item: &T) -> Result<()> {
        self.overtake().await;
        self.stored.put(item).await
    }
    async fn replace_if(&self, item: &T, field: &str, expected: &Value) -> Result<bool> {
        self.overtake().await;
        self.stored.replace_if(item, field, expected).await
    }
    async fn delete(&self, id: &str) -> Result<bool> {
        self.stored.delete(id).await
    }
    async fn get_versioned(&self, id: &str) -> Result<Option<Versioned<T>>> {
        self.stored.get_versioned(id).await
    }
    async fn replace_version(&self, item: &T, version: &Value) -> Result<bool> {
        self.overtake().await;
        self.stored.replace_version(item, version).await
    }
}

/// `agents` as seen by someone who loses a race against each of `rivals`.
fn slower(s: &Setup, rivals: Vec<Rival>) -> Scoped<AgentDefinition> {
    let stored = Arc::new(s.store.repository::<AgentDefinition>());
    Scoped::new(Arc::new(Contested { stored, rivals: Mutex::new(rivals) }), s.catalog.clone())
}

async fn shared_agent() -> (Setup, String) {
    let s = setup().await;
    s.agents.create(&ann(), agent("a"), &UNSAID).await.unwrap();
    let grant = s.agents.grant(&ann(), "a", &to(User, "eve", ReadWrite)).await.unwrap();
    (s, grant.id)
}

async fn grantees(s: &Setup) -> Vec<String> {
    let mut ids: Vec<_> = s.agents.grants(&ann(), "a").await.unwrap().into_iter().map(|g| g.grantee_id).collect();
    ids.sort();
    ids
}

#[tokio::test]
async fn a_save_does_not_bring_back_a_revoked_grant() {
    let (s, grant) = shared_agent().await;
    let agents = s.agents.clone();
    let revoke: Rival = Box::pin(async move {
        agents.revoke(&ann(), "a", &grant).await.unwrap();
    });
    let named = AgentDefinition { name: "saved".into(), ..agent("a") };
    slower(&s, vec![revoke]).update(&ann(), named, &UNSAID).await.unwrap();
    assert!(grantees(&s).await.is_empty());
    assert_eq!(s.agents.get(&ann(), "a").await.unwrap().name, "saved");
}

#[tokio::test]
async fn someone_whose_grant_was_revoked_meanwhile_does_not_save() {
    let (s, grant) = shared_agent().await;
    let agents = s.agents.clone();
    let revoke: Rival = Box::pin(async move {
        agents.revoke(&ann(), "a", &grant).await.unwrap();
    });
    let theirs = AgentDefinition { name: "eve's".into(), ..agent("a") };
    assert_refused(slower(&s, vec![revoke]).update(&eve(), theirs, &UNSAID).await, "404 Agent 'a' not found");
    assert_eq!(s.agents.get(&ann(), "a").await.unwrap().name, "a");
}

#[tokio::test]
async fn grants_keep_each_other_and_the_saved_definition() {
    let (s, grant) = shared_agent().await;
    let (first, second) = (s.agents.clone(), s.agents.clone());
    let save: Rival = Box::pin(async move {
        let named = AgentDefinition { name: "saved".into(), ..agent("a") };
        first.update(&ann(), named, &UNSAID).await.unwrap();
    });
    let share: Rival = Box::pin(async move {
        second.grant(&ann(), "a", &to(User, "bob", Read)).await.unwrap();
    });
    slower(&s, vec![save, share]).grant(&ann(), "a", &to(User, "dan", Read)).await.unwrap();
    assert_eq!(grantees(&s).await, ["bob", "dan", "eve"]);
    assert_eq!(s.agents.get(&ann(), "a").await.unwrap().name, "saved");

    let agents = s.agents.clone();
    let share: Rival = Box::pin(async move {
        agents.grant(&ann(), "a", &to(User, "bob", ReadWrite)).await.unwrap();
    });
    slower(&s, vec![share]).revoke(&ann(), "a", &grant).await.unwrap();
    let left = s.agents.grants(&ann(), "a").await.unwrap();
    assert_eq!(left.iter().find(|g| g.grantee_id == "bob").unwrap().access, ReadWrite);
    assert_eq!(left.len(), 2);
}

#[tokio::test]
async fn a_save_does_not_silently_replace_another_one() {
    let (s, _) = shared_agent().await;
    let agents = s.agents.clone();
    let save: Rival = Box::pin(async move {
        let named = AgentDefinition { name: "first".into(), ..agent("a") };
        agents.update(&ann(), named, &UNSAID).await.unwrap();
    });
    let named = AgentDefinition { name: "second".into(), ..agent("a") };
    let lost = slower(&s, vec![save]).update(&ann(), named, &UNSAID).await;
    assert_refused(lost, "409 Agent 'a' was changed by someone else at the same moment");
    assert_eq!(s.agents.get(&ann(), "a").await.unwrap().name, "first");
}

#[tokio::test]
async fn an_edit_is_made_again_on_the_newer_definition() {
    let (s, _) = shared_agent().await;
    let agents = s.agents.clone();
    let save: Rival = Box::pin(async move {
        let named = AgentDefinition { name: "first".into(), ..agent("a") };
        agents.update(&ann(), named, &UNSAID).await.unwrap();
    });
    let describe = |mut stored: AgentDefinition| async move {
        stored.description = Some("described".into());
        Ok(stored)
    };
    let saved = slower(&s, vec![save]).edit(&ann(), "a", &UNSAID, describe).await.unwrap();
    assert_eq!((saved.name.as_str(), saved.description.as_deref()), ("first", Some("described")));
    // Stored to the millisecond.
    let stored = s.agents.get(&ann(), "a").await.unwrap();
    assert_eq!(stored, AgentDefinition { updated_at: stored.updated_at, ..saved });
    assert_eq!(grantees(&s).await, ["eve"]);
}

#[tokio::test]
async fn giving_up_is_said() {
    let (s, _) = shared_agent().await;
    let rival = |i: u32| -> Rival {
        let agents = s.agents.clone();
        let access = if i % 2 == 0 { Read } else { ReadWrite };
        Box::pin(async move { drop(agents.grant(&ann(), "a", &to(User, "bob", access)).await.unwrap()) })
    };
    let lost = slower(&s, (0..200).map(rival).collect()).grant(&ann(), "a", &to(User, "dan", Read)).await;
    assert_refused(lost, "409 Agent 'a' is being changed by too many others; try again");
}

/// Deleting a workflow withdraws its grants from definitions others change.
#[tokio::test]
async fn forgetting_a_workflow_keeps_other_changes() {
    let (s, _) = shared_agent().await;
    s.workflows.create(&eve(), workflow("w", json!([])), &UNSAID).await.unwrap();
    s.agents.grant(&ann(), "a", &to(GranteeType::Workflow, "w", Read)).await.unwrap();
    let agents = s.agents.clone();
    let save: Rival = Box::pin(async move {
        let named = AgentDefinition { name: "saved".into(), ..agent("a") };
        agents.update(&ann(), named, &UNSAID).await.unwrap();
    });
    let stored = Arc::new(s.store.repository::<AgentDefinition>());
    let contested = Arc::new(Contested { stored, rivals: Mutex::new(vec![save]) });
    let catalog = Arc::new(Catalog::new(None).with::<AgentDefinition>(contested));
    let workflows = Scoped::<WorkflowDefinition>::new(Arc::new(s.store.repository()), catalog);
    workflows.delete(&eve(), "w").await.unwrap();
    assert_eq!(grantees(&s).await, ["eve"]);
    assert_eq!(s.agents.get(&ann(), "a").await.unwrap().name, "saved");
}

/// The futures must be usable from request handlers.
#[test]
fn an_edit_can_move_between_threads() {
    fn send<T: Send>(_: T) {}
    fn check(agents: &Scoped<AgentDefinition>) {
        send(agents.edit(&Caller::System, "a", &UNSAID, |stored| async { Ok(stored) }));
    }
    let _ = check;
}

fn from_git(blob: &str) -> Value {
    json!({"repo_id": "r", "repo_name": "R", "path": "a.yaml", "commit": blob, "blob": blob})
}

fn synced(fields: Value) -> AgentDefinition {
    let mut item =
        json!({"id": "a", "name": "old", "description": "old", "max_concurrency": 1, "source": from_git("c1")});
    item.as_object_mut().unwrap().extend(fields.as_object().unwrap().clone());
    serde_json::from_value(item).unwrap()
}

/// Ann changes the name to `new`, which is pushed as `c2`. Before it can be
/// stored somebody else stores `theirs`, or deletes the agent.
async fn pushed_too_late(ours: Value, theirs: Option<Value>) -> (Setup, Result<AgentDefinition>) {
    let s = setup().await;
    s.agents.create(&Caller::System, synced(json!({})), &scope(Visibility::Public)).await.unwrap();
    let stored = s.store.repository::<AgentDefinition>();
    let rival: Rival = Box::pin(async move {
        match theirs {
            Some(theirs) => stored.put(&synced(theirs)).await.unwrap(),
            None => drop(stored.delete("a").await.unwrap()),
        }
    });
    let agents = slower(&s, vec![rival]);
    let read = agents.read(&Caller::System, "a").await.unwrap();
    let mut change = agents.check_change(&Caller::System, synced(ours), read, &UNSAID).await.unwrap();
    let source = serde_json::from_value(from_git("c2")).unwrap();
    change.parts().1.source = Some(source);
    let saved = agents.store_written_back(change).await;
    (s, saved)
}

#[tokio::test]
async fn what_was_pushed_is_joined_with_what_others_changed() {
    let new = json!({"name": "new"});
    // What somebody else stored; the refusal; name, limit and blob after it.
    let cases = [
        // A change repositories do not know.
        (json!({"max_concurrency": 5}), None, ("new", Some(5), "c2")),
        // The sync has our commit already.
        (json!({"name": "new", "source": from_git("c2")}), None, ("new", Some(1), "c2")),
        // Another file changed in git before our push.
        (json!({"source": {"commit": "c0", "blob": "c1"}}), None, ("new", Some(1), "c2")),
        // Git moved on after our push.
        (
            json!({"name": "git", "source": from_git("c3")}),
            Some("409 Agent 'a' was changed again"),
            ("git", Some(1), "c3"),
        ),
        // The repository let go of it.
        (json!({"source": null}), None, ("new", Some(1), "")),
    ];
    for (theirs, refusal, expected) in cases {
        let (s, saved) = pushed_too_late(new.clone(), Some(theirs.clone())).await;
        match refusal {
            Some(refusal) => assert_refused(saved, refusal),
            None => drop(saved.unwrap()),
        }
        let stored = s.agents.get(&Caller::System, "a").await.unwrap();
        let blob = stored.source.as_ref().map_or("", |s| s.blob.as_str());
        assert_eq!((stored.name.as_str(), stored.max_concurrency, blob), expected, "{theirs}");
    }
}

#[tokio::test]
async fn a_field_two_people_changed_is_named_and_the_rest_is_stored() {
    let ours = json!({"name": "new", "max_concurrency": 3});
    let (s, saved) = pushed_too_late(ours, Some(json!({"max_concurrency": 5}))).await;
    assert_refused(saved, "409 Agent 'a' was saved, except for max_concurrency: someone else changed that");
    let stored = s.agents.get(&Caller::System, "a").await.unwrap();
    assert_eq!((stored.name.as_str(), stored.max_concurrency), ("new", Some(5)));
    assert_eq!(stored.source.unwrap().blob, "c2");
}

#[tokio::test]
async fn a_pushed_change_of_something_deleted_is_a_conflict() {
    let (s, saved) = pushed_too_late(json!({"name": "new"}), None).await;
    assert_refused(saved, "409 Agent 'a' was deleted by someone else at the same moment");
    assert_eq!(s.agents.find(&Caller::System, "a").await.unwrap(), None);
}

/// Until it is pushed, a change is to be made again on what is stored now.
#[tokio::test]
async fn an_outdated_change_is_not_stored() {
    let (s, _) = shared_agent().await;
    let read = s.agents.read(&ann(), "a").await.unwrap();
    s.agents.grant(&ann(), "a", &to(User, "bob", Read)).await.unwrap();
    let named = AgentDefinition { name: "saved".into(), ..agent("a") };
    let change = s.agents.check_change(&ann(), named, read, &UNSAID).await.unwrap();
    assert_eq!(s.agents.store_change(change).await.unwrap(), None);
    assert_eq!(s.agents.get(&ann(), "a").await.unwrap().name, "a");
}

/// Two chats of one user that both start their first work.
#[tokio::test]
async fn what_carrier_keeps_for_a_user_is_there_for_both_who_need_it() {
    let s = setup().await;
    let workflows = s.workflows.clone();
    let other: Rival = Box::pin(async move {
        workflows.keep_for(&ann(), kept()).await.unwrap();
    });
    let stored = Arc::new(s.store.repository::<WorkflowDefinition>());
    let contested = Arc::new(Contested { stored, rivals: Mutex::new(vec![other]) });
    let late = Scoped::new(contested, s.catalog.clone()).keep_for(&ann(), kept()).await.unwrap();
    assert_eq!(late, s.workflows.get(&ann(), &late.id).await.unwrap());
}
