use carrier_core::model::{Caller, Permission, Visibility as Seen};
use carrier_core::{json, Error};

use super::*;
use crate::model::EnrollmentStatus;
use crate::testing::user;

#[tokio::test]
async fn enrollment_by_number() {
    let world = world();
    let body = json!({"hostname": "box", "os": "linux", "agents": ["claude", "bad name", "codex", "claude"], "default_agent": "codex", "device_key": {"kty": "k"}});
    let new = world.enrollments.create(&body, Some("1.2.3.4")).await.unwrap();
    let poll = |token: &str| {
        let (token, id) = (token.to_owned(), new.enrollment_id.clone());
        let enrollments = &world.enrollments;
        async move { enrollments.poll(&id, Some(&token), None, "u").await }
    };
    assert_eq!(poll(&new.poll_token).await, Ok(Poll::Pending));
    assert!(matches!(poll("other").await, Err(Error::NotFound(_))));
    let typed = format!("{} {}", &new.code[..3], &new.code[3..]);
    let found = world.enrollments.lookup(&typed, "user:u").await.unwrap();
    assert_eq!(
        (found.agents, found.default_agent.as_deref(), found.request_ip.as_deref()),
        (vec!["claude".into(), "codex".into()], Some("codex"), Some("1.2.3.4"))
    );

    let caller = user("u", &[Permission::Admin, Permission::Write]);
    world.machines.require_enroller(&caller).unwrap();
    let approval = Approval { name: None, ownership: Machines::ownership(&caller, Seen::Private, None).unwrap() };
    let runner =
        world.enrollments.approve(&new.enrollment_id, &new.code, "user:u", &caller, approval.clone()).await.unwrap();
    assert_eq!(
        (runner.name.as_str(), runner.ownership.owner_id.as_deref(), runner.device_key_thumbprint.as_deref()),
        ("box", Some("u"), Some("t-k"))
    );
    assert!(world.enrollments.approve(&new.enrollment_id, &new.code, "user:u", &caller, approval).await.is_err());

    let Poll::Approved { runner_id, token, .. } = poll(&new.poll_token).await.unwrap() else { panic!() };
    assert_eq!(runner_id, runner.id);
    assert_eq!(poll(&new.poll_token).await, Ok(Poll::Consumed));
    assert_eq!(world.sockets.authenticate(Some(&format!("Bearer {token}"))).await.unwrap().id, runner.id);
    for wrong in [None, Some("Bearer x"), Some("Bearer rnr.secret"), Some(&*format!("Bearer {}.no", runner.id))] {
        assert!(matches!(world.sockets.authenticate(wrong).await, Err(Error::Unauthorized(_))));
    }
    let agent = world.machines.agent_for(&runner, "claude", None, None).await.unwrap();
    assert_eq!((agent.id.as_str(), agent.name.as_str()), ("box-claude", "claude on box"));
}

#[test]
fn poll_answers_are_what_the_proxy_reads() {
    assert_eq!(json!(Poll::Pending), json!({"status": "pending"}));
    let approved = Poll::Approved { runner_id: "r".into(), runner_name: "n".into(), token: "r.s".into() };
    assert_eq!(json!(approved), json!({"status": "approved", "runner_id": "r", "runner_name": "n", "token": "r.s"}));
}

#[tokio::test]
async fn wrong_numbers_and_floods_are_limited() {
    let world = world();
    for _ in 0..5 {
        assert!(matches!(world.enrollments.lookup("12", "u").await, Err(Error::NotFound(_))));
    }
    assert!(matches!(world.enrollments.lookup("12", "u").await, Err(Error::Exhausted(_))));
    assert!(matches!(world.enrollments.lookup("12", "other").await, Err(Error::NotFound(_))));
    for _ in 0..10 {
        world.enrollments.create(&json!({}), Some("ip")).await.unwrap();
    }
    assert!(matches!(world.enrollments.create(&json!({}), Some("ip")).await, Err(Error::Exhausted(_))));
}

#[tokio::test]
async fn a_denied_machine_is_told() {
    let world = world();
    let new = world.enrollments.create(&json!({}), None).await.unwrap();
    world.enrollments.deny(&new.enrollment_id, &new.code, "u", &Caller::System).await.unwrap();
    assert_eq!(world.enrollments.poll(&new.enrollment_id, Some(&new.poll_token), None, "u").await, Ok(Poll::Denied));
}

#[tokio::test]
async fn a_listed_machine_needs_no_person_but_a_proof() {
    let world = world();
    let new = world.enrollments.create(&json!({"device_key": {"kty": "listed"}, "hostname": "h"}), None).await.unwrap();
    let poll = |proof: String| {
        let (enrollments, new) = (&world.enrollments, new.clone());
        async move {
            enrollments.poll(&new.enrollment_id, Some(&new.poll_token), Some(&proof), "https://c/poll").await.unwrap()
        }
    };
    assert_eq!(poll("forged".into()).await, Poll::Pending);
    let approved = poll(format!("listed/GET/https://c/poll/{}", new.poll_token)).await;
    assert!(matches!(approved, Poll::Approved { runner_id, .. } if runner_id == "build-box"));
    let runner = world.hub.runners.get("build-box").await.unwrap().unwrap();
    assert_eq!((runner.hostname.as_str(), runner.approved_by.as_deref()), ("h", Some("repo:x")));
}

#[tokio::test]
async fn another_device_key_needs_a_proof_by_the_current_one() {
    let world = world();
    let runner = add(&world, json!({"id": "r"})).await;
    let set = |runner: Runner, key: &'static str, proof: Option<&'static str>| {
        let enrollments = &world.enrollments;
        async move { enrollments.set_device_key(&shown(&runner), &json!({"kty": key}), "tok", proof, "u").await }
    };
    assert_eq!(set(runner, "a", None).await.unwrap(), "t-a");
    let runner = world.hub.runners.get("r").await.unwrap().unwrap();
    assert!(matches!(set(runner.clone(), "b", None).await, Err(Error::Forbidden(_))));
    assert!(matches!(set(runner.clone(), "b", Some("b/PUT/u/tok")).await, Err(Error::Forbidden(_))));
    assert_eq!(set(runner, "b", Some("a/PUT/u/tok")).await.unwrap(), "t-b");
}

/// Lets others go first whenever it is asked for something.
struct Slow(Arc<dyn Repository<RunnerEnrollment>>);

#[async_trait]
impl Repository<RunnerEnrollment> for Slow {
    async fn get(&self, id: &str) -> Result<Option<RunnerEnrollment>> {
        tokio::task::yield_now().await;
        self.0.get(id).await
    }
    async fn list(&self) -> Result<Vec<RunnerEnrollment>> {
        self.0.list().await
    }
    async fn find(&self, filter: Object) -> Result<Vec<RunnerEnrollment>> {
        tokio::task::yield_now().await;
        self.0.find(filter).await
    }
    async fn insert(&self, item: &RunnerEnrollment) -> Result<()> {
        self.0.insert(item).await
    }
    async fn put(&self, item: &RunnerEnrollment) -> Result<()> {
        self.0.put(item).await
    }
    async fn replace_if(&self, item: &RunnerEnrollment, field: &str, expected: &Value) -> Result<bool> {
        self.0.replace_if(item, field, expected).await
    }
    async fn delete(&self, id: &str) -> Result<bool> {
        self.0.delete(id).await
    }
}

#[tokio::test]
async fn guessing_in_parallel_does_not_help() {
    let store = MemoryStore::new();
    let requests = Arc::new(Slow(Arc::new(store.repository::<RunnerEnrollment>())));
    let world = world_of(store, requests, "http://127.0.0.1:1");
    let new = world.enrollments.create(&json!({}), None).await.unwrap();
    let wrong = if new.code == "000000" { "000001" } else { "000000" };
    let guesses = futures::future::join_all((0..50).map(|_| world.enrollments.lookup(wrong, "u"))).await;
    let answered = guesses.iter().filter(|guess| matches!(guess, Err(Error::NotFound(_)))).count();
    assert_eq!(answered, 5);
    // The right number costs nothing.
    for _ in 0..10 {
        world.enrollments.lookup(&new.code, "other").await.unwrap();
    }
}

#[tokio::test]
async fn an_approval_that_is_still_being_written_is_waited_for() {
    let store = MemoryStore::new();
    let requests = Arc::new(store.repository::<RunnerEnrollment>());
    let world = world_of(store, requests.clone(), "http://127.0.0.1:1");
    let new = world.enrollments.create(&json!({}), None).await.unwrap();
    let mut request = requests.get(&new.enrollment_id).await.unwrap().unwrap();
    (request.status, request.runner_id) = (EnrollmentStatus::Approved, Some("r".into()));
    requests.put(&request).await.unwrap();
    let poll = || world.enrollments.poll(&new.enrollment_id, Some(&new.poll_token), None, "u");
    assert_eq!(poll().await, Ok(Poll::Pending));
    add(&world, json!({"id": "r"})).await;
    assert!(matches!(poll().await, Ok(Poll::Approved { .. })), "the credential was not used up");
}

#[test]
fn secrets_are_not_in_debug_output() {
    let approved = Poll::Approved { runner_id: "r".into(), runner_name: "n".into(), token: "r.secret".into() };
    assert_eq!(format!("{approved:?}"), "Approved { runner_id: \"r\", .. }");
}
