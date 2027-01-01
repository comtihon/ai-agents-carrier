//! The shipped review workflow behind the shipped rule: whatever happens to a
//! pull request while it is reviewed, no approval outlives what was reviewed,
//! and what is there in the end gets a review.

use carrier_core::ports::RunFilter;

use super::reviews::{verdict, APPROVAL};
use super::*;
use crate::github::router::RouterConfig;
use crate::github::ReconcileJob;

const PULL: &str = "GET /repos/acme/api/pulls/7";
const REVIEWS: &str = "GET /repos/acme/api/pulls/7/reviews";
const DISMISSED: &str = "PUT /repos/acme/api/pulls/7/reviews/5/dismissals";

struct Flow {
    world: World,
    store: Store,
    runs: Arc<RunService>,
    router: Arc<Router>,
}

/// Pull request 7 of a person, at `sha` and into `base`.
fn pr(sha: &str, base: &str) -> Value {
    with(
        pull(),
        json!({
            "user": {"login": "ada", "type": "User"}, "updated_at": format!("2026-12-25T10:00:00Z{base}"),
            "head": {"ref": "feature", "sha": sha, "repo": {"full_name": "acme/api"}},
            "base": {"ref": base, "repo": {"full_name": "acme/api"}},
        }),
    )
}

fn event(action: &str, pull_request: Value) -> Value {
    json!({
        "action": action, "installation": {"id": 42}, "repository": {"full_name": "acme/api"},
        "pull_request": pull_request,
    })
}

fn retargeted(sha: &str, from: &str, to: &str) -> Value {
    with(event("edited", pr(sha, to)), json!({"changes": {"base": {"ref": {"from": from}}}}))
}

/// GitHub has the pull request like this now.
fn is_now(hub: &Hub, pull_request: Value) {
    let sha = pull_request["head"]["sha"].as_str().unwrap().to_owned();
    let base = pull_request["base"]["ref"].as_str().unwrap().to_owned();
    hub.api.on(&format!("GET {REPO}/git/ref/heads/{base}"), 200, json!({"object": {"sha": "tip"}}));
    hub.pulls(&[pull_request]);
    hub.compared("tip", &sha, 0);
    hub.checks(&sha, green());
}

impl Flow {
    async fn new() -> Self {
        let world = World::reviewing(green()).await;
        is_now(&world.hub, pr("abc123", "staging"));
        world.hub.api.on(DISMISSED, 200, json!({}));
        let (store, runs, workflow_id) = world.service().await;
        let setups: Value = serde_norway::from_str(include_str!("../../packs/github/setups.yaml")).unwrap();
        let rule = with(setups[0]["rules"][0].clone(), json!({"repos": ["acme/api"], "workflow_id": workflow_id}));
        world.hub.policy(json!({"rules": [rule]})).await;
        let router = Router::new(world.hub.github.clone(), store.runs(), runs.clone(), RouterConfig::default());
        Self { world, store, runs, router: Arc::new(router) }
    }

    /// The next review answers with `answer`; meanwhile the pull request
    /// becomes this and GitHub sends `payload`.
    fn overtaken(&self, answer: &'static str, now: Value, payload: Value) {
        let (mail, router) = (self.world.mail.clone(), self.router.clone());
        self.world.visit("review", move |hub| {
            is_now(hub, now);
            mail.lock().unwrap().push((router, payload));
            verdict(answer, "a.rs:3 panics")
        });
    }

    fn passes(&self) {
        self.world.visit("review", |_| verdict("pass", ""));
    }

    async fn deliver(&self, payload: Value) {
        deliver(&self.router, &payload).await;
        self.runs.idle().await;
    }

    async fn reconcile(&self) -> Value {
        let params = object(json!({"min_age_minutes": 0}));
        let done = ReconcileJob::new(self.router.clone()).run(params).await.unwrap();
        self.runs.idle().await;
        done
    }

    /// How the runs ended.
    async fn ended(&self) -> Vec<RunStatus> {
        let (mut runs, _) = self.store.runs().list(&RunFilter { limit: 50, ..RunFilter::default() }).await.unwrap();
        runs.sort_by_key(|run| run.created_at);
        runs.iter().map(|run| run.status).collect()
    }

    /// Verdict and commit of each review, and nobody waits for another.
    async fn reviews(&self) -> Vec<(String, String)> {
        self.world.assert_visited();
        self.world.posted().await.into_iter().map(|(event, commit, _)| (event, commit)).collect()
    }
}

fn approved(commit: &str) -> (String, String) {
    ("APPROVE".into(), commit.into())
}

#[tokio::test]
async fn a_push_during_the_review_gets_one_review() {
    let flow = Flow::new().await;
    flow.overtaken("pass", pr("newer", "staging"), event("synchronize", pr("newer", "staging")));
    flow.passes();
    flow.deliver(event("opened", pr("abc123", "staging"))).await;
    assert_eq!(flow.reviews().await, [approved("newer")]);
    assert_eq!(flow.reconcile().await["missed_started"], 0);
    assert_eq!(flow.ended().await, [RunStatus::Completed]);
}

#[tokio::test]
async fn a_new_base_branch_during_the_review_gets_a_review_too() {
    let flow = Flow::new().await;
    flow.overtaken("pass", pr("abc123", "main"), retargeted("abc123", "staging", "main"));
    flow.passes();
    flow.deliver(event("opened", pr("abc123", "staging"))).await;
    assert_eq!(flow.reviews().await, [approved("abc123")]);
    assert_eq!(flow.reconcile().await["missed_started"], 0);
}

/// Everything a run can still look at is over when the push arrives.
#[tokio::test]
async fn a_push_right_before_the_end_of_the_run_voids_the_approval_and_gets_a_run() {
    let count = |calls: Vec<String>| calls.iter().filter(|call| *call == PULL).count();
    let looks = {
        let flow = Flow::new().await;
        flow.passes();
        flow.deliver(event("opened", pr("abc123", "staging"))).await;
        count(flow.world.hub.api.calls(PULL).await)
    };

    let flow = Flow::new().await;
    let (mail, router) = (flow.world.mail.clone(), flow.router.clone());
    flow.world.visit("review", move |_| {
        mail.lock().unwrap().push((router, event("synchronize", pr("newer", "staging"))));
        verdict("pass", "")
    });
    // The delivery looks at it as well, and the last look is that of `on_finish`.
    let api = &flow.world.hub.api;
    api.on(PULL, 200, pr("abc123", "staging"));
    for _ in 1..looks {
        api.then(PULL, 200, pr("abc123", "staging"));
    }
    api.then(PULL, 200, pr("newer", "staging"));
    let given = json!([{"id": 5, "user": {"login": "carrier-test[bot]"}, "state": "APPROVED", "commit_id": "abc123"}]);
    api.on(REVIEWS, 200, json!([])).then(REVIEWS, 200, given);
    flow.deliver(event("opened", pr("abc123", "staging"))).await;
    assert_eq!(flow.reviews().await, [approved("abc123")]);
    assert_eq!(api.calls(DISMISSED).await.len(), 1);

    api.on(REVIEWS, 200, json!([]));
    is_now(&flow.world.hub, pr("newer", "staging"));
    flow.passes();
    assert_eq!(flow.reconcile().await["missed_started"], 1);
    assert_eq!(flow.reviews().await, [approved("abc123"), approved("newer")]);
    assert_eq!(flow.reconcile().await["missed_started"], 0);
}

/// One run reviews three commits at most; the next one goes on.
#[tokio::test]
async fn pushes_without_end_do_not_keep_a_run_busy_forever() {
    let flow = Flow::new().await;
    for sha in ["b", "c", "d"] {
        flow.overtaken("pass", pr(sha, "staging"), event("synchronize", pr(sha, "staging")));
    }
    flow.deliver(event("opened", pr("abc123", "staging"))).await;
    assert_eq!((flow.ended().await, flow.reviews().await), (vec![RunStatus::Failed], vec![]));
    flow.passes();
    assert_eq!(flow.reconcile().await["missed_started"], 1);
    assert_eq!(flow.reviews().await, [approved("d")]);
}

#[tokio::test]
async fn a_new_base_branch_after_the_approval_starts_again() {
    let flow = Flow::new().await;
    flow.passes();
    flow.deliver(event("opened", pr("abc123", "staging"))).await;
    // Another title is no other change.
    let edited = with(event("edited", pr("abc123", "staging")), json!({"changes": {"title": {"from": "x"}}}));
    flow.deliver(edited).await;
    assert_eq!(flow.reviews().await, [approved("abc123")]);

    let api = &flow.world.hub.api;
    let given = json!([{"id": 5, "user": {"login": "carrier-test[bot]"}, "state": "APPROVED", "commit_id": "abc123"}]);
    api.on(REVIEWS, 200, given).then(REVIEWS, 200, json!([]));
    is_now(&flow.world.hub, pr("abc123", "main"));
    flow.world.visit("review", |_| verdict("fail", "not for main"));
    flow.deliver(retargeted("abc123", "staging", "main")).await;
    assert_eq!(api.calls(DISMISSED).await.len(), 1);
    assert_eq!(flow.reviews().await[1..], [("REQUEST_CHANGES".to_owned(), "abc123".to_owned())]);
    // GitHub delivers at least once.
    flow.deliver(retargeted("abc123", "staging", "main")).await;
    assert_eq!(flow.ended().await.len(), 2);
}

/// A flaky check is run again and turns green: no second review is paid for.
#[tokio::test]
async fn an_approval_held_back_for_the_checks_follows_them() {
    let flow = Flow::new().await;
    flow.world.hub.checks("abc123", red());
    flow.passes();
    flow.deliver(event("opened", pr("abc123", "staging"))).await;
    assert_eq!(flow.reviews().await, [("COMMENT".to_owned(), "abc123".to_owned())]);
    assert_eq!(flow.reconcile().await["approved"], 0);
    flow.world.hub.checks("abc123", green());
    assert_eq!(flow.reconcile().await["approved"], 1);
    assert_eq!(flow.world.posted().await[1], ("APPROVE".into(), "abc123".into(), APPROVAL.into()));
    assert_eq!((flow.reconcile().await["approved"].clone(), flow.ended().await.len()), (json!(0), 1));
}

#[tokio::test]
async fn a_held_approval_is_only_for_what_was_reviewed() {
    // Pushed, retargeted, closed, or the reviews were switched off.
    for (now, enabled) in [
        (pr("newer", "staging"), true),
        (pr("abc123", "main"), true),
        (with(pr("abc123", "staging"), json!({"state": "closed"})), true),
        (pr("abc123", "staging"), false),
    ] {
        let flow = Flow::new().await;
        flow.world.hub.checks("abc123", red());
        flow.passes();
        flow.deliver(event("opened", pr("abc123", "staging"))).await;
        let mut policy = json!(flow.world.hub.github.policy().await.unwrap());
        policy["rules"][0]["enabled"] = json!(enabled);
        flow.world.hub.policy(policy).await;
        is_now(&flow.world.hub, now.clone());
        assert_eq!(flow.reconcile().await["approved"], 0, "{now}");
        // And it does not come back.
        is_now(&flow.world.hub, pr("abc123", "staging"));
        assert_eq!((flow.reconcile().await["approved"].clone(), flow.reviews().await.len()), (json!(0), 1), "{now}");
    }
}
