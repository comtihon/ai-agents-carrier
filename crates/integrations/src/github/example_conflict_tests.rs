//! Conflicts that come after `packs/github/fix-pull-requests.yaml` was done.

use super::*;

const APPROVED: &str = "carrier-approved";

/// The rule of docs/github-setup.md, "Dependabot, from zero".
fn documented_policy() -> Value {
    let page = include_str!("../../../../docs/github-setup.md").replace("\r\n", "\n");
    let rules = page.split("```yaml\n").find(|block| block.starts_with("rules:")).unwrap();
    serde_norway::from_str(rules.split("```").next().unwrap()).unwrap()
}

/// What the setup "Keep dependencies up to date" installs, with what it includes.
fn shipped_policy() -> Value {
    let setups: Value = serde_norway::from_str(include_str!("../../packs/github/setups.yaml")).unwrap();
    let chosen = setups.as_array().unwrap().iter().filter(|setup| setup["key"] != "review");
    json!({"rules": chosen.flat_map(|setup| setup["rules"].as_array().cloned().unwrap_or_default()).collect::<Vec<_>>()})
}

impl World {
    /// The last check of pull request 7 finished; the event the run got.
    async fn check_finished(&self) -> Value {
        let event = json!({
            "action": "completed", "installation": {"id": 42}, "repository": {"full_name": "acme/api"},
            "check_run": {"name": "test", "head_sha": "abc123", "status": "completed", "conclusion": "success",
                          "pull_requests": [{"number": 7, "base": {"ref": "staging"}, "head": {"ref": "b"}}]},
        });
        self.hub.deliver("check_run", "first", &event).await;
        self.started().await
    }

    /// The event of the run that was started last, which is done from here on.
    async fn started(&self) -> Value {
        let request = self.hub.starter.requests().pop().expect("nothing was started");
        self.hub.starter.runs.0.lock().unwrap().last_mut().unwrap().status = RunStatus::Completed;
        request.state["trigger_payload"].clone()
    }

    /// Another pull request was merged, and this one conflicts now.
    fn conflicts(&self, labels: &[&str]) {
        let labels: Vec<Value> = labels.iter().map(|name| json!({"name": name})).collect();
        let user = json!({"login": self.author});
        self.hub.compared("tip", "abc123", 1);
        self.hub.pulls(&[with(pull(), json!({"mergeable": false, "labels": labels, "user": user}))]);
    }

    /// Runs `github.reconcile` started for conflicts.
    async fn reconciled(&self) -> Value {
        let params = object(json!({"min_age_minutes": 0}));
        self.hub.reconciler().run(params).await.unwrap()["conflicts_started"].clone()
    }

    fn resolves(&self) {
        self.visit("repair", |hub| {
            pushed(hub, "merged");
            answer(true, json!({"coder": coder(Some("merged")), "qa": qa("pass")}))
        });
    }
}

#[tokio::test]
async fn a_conflict_after_the_approval_leads_to_a_new_approval() {
    for policy in [documented_policy(), shipped_policy()] {
        let world = World::new(green()).await;
        world.hub.policy(policy).await;
        let event = world.check_finished().await;
        world.visit("validate", |_| answer(true, json!({"qa": qa("pass")})));
        world.run_for(event).await;
        assert_eq!(world.labels().await, [APPROVED]);

        world.conflicts(&[APPROVED]);
        let unapprove = format!("DELETE {REPO}/issues/7/labels/carrier%2Dapproved");
        world.hub.api.on(&unapprove, 200, json!([]));
        assert_eq!(world.reconciled().await, 1);
        let event = world.started().await;
        let before = world.hub.writes().await.len();
        world.resolves();
        assert_eq!(world.run_for(event).await.status, RunStatus::Completed);
        // The old approval is gone before anything else changes: GitHub reports
        // the new one, and it never stands on a head QA did not see.
        let label = format!("POST {REPO}/issues/7/labels");
        let release = format!("DELETE {REPO}/issues/7/labels/carrier%2Dfixing");
        let writes = world.hub.writes().await.split_off(before);
        let waits = format!("DELETE {REPO}/issues/7/labels/carrier%2Dwaiting");
        let record = format!("POST {REPO}/issues/7/comments");
        assert_eq!(writes, [unapprove, waits, label.clone(), release.clone(), record, label, release]);
        assert_eq!(world.labels().await.last().unwrap(), APPROVED);
    }
}

/// It never had the label that is removed first, and gets none.
#[tokio::test]
async fn a_later_conflict_of_a_persons_pull_request_is_resolved_too() {
    let world = World { author: "ada", ..World::new(red()).await };
    world.hub.policy(shipped_policy()).await;
    world.hub.pulls(&[with(pull(), json!({"user": {"login": "ada"}}))]);
    let event = world.check_finished().await;
    assert_eq!(event["pr_author"], "ada");
    world.conflicts(&[]);
    assert_eq!(world.reconciled().await, 1);
    let event = world.started().await;
    world.resolves();
    assert_eq!(world.run_for(event).await.status, RunStatus::Completed);
    assert!(world.labels().await.is_empty() && world.comments().await.is_empty());
}

/// `on_conflict` and `restart_on_conflict` in one rule: every conflict gets one
/// run, whichever job sees it first.
#[tokio::test]
async fn a_conflict_is_worked_on_once() {
    let sweep = |world: &World| {
        let job = world.hub.sweeper();
        async move { job.run(Object::new()).await.unwrap()["started"].clone() }
    };
    // The workflow approved a head it pushed itself, so that head has no run.
    let world = World::new(green()).await;
    world.hub.policy(shipped_policy()).await;
    world.check_finished().await;
    let mut pr = with(pull(), json!({"mergeable": false, "labels": [{"name": APPROVED}]}));
    pr["head"]["sha"] = json!("fixed");
    world.hub.checks("fixed", green());
    world.hub.pulls(&[pr]);
    assert_eq!(world.reconciled().await, 1);
    world.started().await;
    assert_eq!(sweep(&world).await, 0);

    // Nobody has worked on this one.
    let world = World::new(green()).await;
    world.hub.policy(shipped_policy()).await;
    world.conflicts(&[]);
    assert_eq!(world.reconciled().await, 0);
    assert_eq!(sweep(&world).await, 1);
    assert_eq!((world.reconciled().await, sweep(&world).await), (json!(0), json!(0)));
}
