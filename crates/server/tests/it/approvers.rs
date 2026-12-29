//! Which approvals a user may answer.

use carrier_core::ports::LeaseStore;
use carrier_core::{json, Value};
use carrier_steps::approvals::NewCase;

use crate::access::{Guarded, ADMINS_WRITE};

/// Ann and Bob are writers; Ada, a super admin, decides their levels.
struct Office {
    guarded: Guarded,
    ada: String,
    ann: String,
    bob: String,
}

impl Office {
    async fn new() -> Self {
        let guarded = Guarded::with(&ADMINS_WRITE, crate::integrations::plugins(Default::default())).await;
        let (ada, ann, bob) =
            (guarded.token("ada", "ADMIN"), guarded.token("ann", "WRITER"), guarded.token("bob", "WRITER"));
        let office = Self { guarded, ada, ann, bob };
        for token in [&office.ann, &office.bob] {
            office.call(token, "GET", "/me", json!({})).await.expect(200);
        }
        office
    }

    async fn call(&self, token: &str, method: &str, path: &str, body: Value) -> crate::support::Reply {
        self.guarded.call(Some(token), method, &format!("/api/v1{path}"), body).await
    }

    async fn limit(&self, sub: &str, level: &str) {
        let saved = self.call(&self.ada, "PUT", &format!("/users/{sub}/approvals"), json!({ "level": level })).await;
        assert_eq!(saved.expect(200)["approvals"], level);
    }

    /// A workflow of Ann's, with a run that waits; the id of the run.
    async fn waiting(&self, id: &str, approvers: Value) -> String {
        let ask = json!({ "id": "ask", "type": "human_approval", "message": "Go?", "approvers": approvers });
        self.run(json!({ "id": id, "name": id, "steps": [ask], "visibility": "public" })).await
    }

    /// Save it as Ann's; the id of a run of it that waits.
    async fn run(&self, workflow: Value) -> String {
        let run = json!({ "workflow_id": workflow["id"], "user_request": "go" });
        self.call(&self.ann, "POST", "/workflows", workflow).await.expect(201);
        let run = self.call(&self.ann, "POST", "/workflows/runs", run).await.expect(200);
        let run = run["id"].as_str().unwrap().to_owned();
        self.until(&run, "waiting_approval").await;
        run
    }

    async fn until(&self, run: &str, status: &str) {
        for _ in 0..500 {
            let shown = self.call(&self.ann, "GET", &format!("/workflows/runs/{run}"), json!({})).await.expect(200);
            if shown["status"] == status {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        panic!("{run} never became {status}");
    }

    async fn count(&self, token: &str) -> (u64, u64) {
        let found = self.call(token, "GET", "/approvals/pending/count", json!({})).await.expect(200);
        (found["count"].as_u64().unwrap(), found["runs"].as_u64().unwrap())
    }
}

#[tokio::test]
async fn only_super_admins_give_levels_and_nobody_starts_with_less() {
    let office = Office::new().await;
    assert_eq!(office.call(&office.bob, "GET", "/me", json!({})).await.expect(200)["approvals"], "all");
    office.call(&office.bob, "PUT", "/users/bob/approvals", json!({ "level": "all" })).await.expect(403);
    office.call(&office.ada, "PUT", "/users/bob/approvals", json!({ "level": "some" })).await.expect(422);
    office.call(&office.ada, "PUT", "/users/nobody/approvals", json!({ "level": "none" })).await.expect(404);
    office.limit("bob", "personal").await;
    assert_eq!(office.call(&office.bob, "GET", "/me", json!({})).await.expect(200)["approvals"], "personal");
}

#[tokio::test]
async fn a_waiting_run_is_decided_by_its_approvers() {
    let office = Office::new().await;
    let (open, named) = (office.waiting("open", json!([])).await, office.waiting("named", json!(["bob"])).await);
    assert_eq!(office.count(&office.bob).await, (0, 2));
    let approve = |run: &str| format!("/workflows/runs/{run}/approve");

    office.limit("bob", "none").await;
    assert_eq!(office.count(&office.bob).await, (0, 0));
    for path in [approve(&named), format!("/workflows/runs/{named}/reject"), format!("/callbacks/{named}/approve")] {
        office.call(&office.bob, "POST", &path, json!({})).await.expect(403);
    }

    office.limit("bob", "personal").await;
    assert_eq!(office.count(&office.bob).await, (0, 1));
    let listed = office.call(&office.bob, "GET", "/workflows/runs", json!({})).await.expect(200);
    for run in listed["runs"].as_array().unwrap() {
        assert_eq!(run["can_approve"], run["id"] == named.as_str(), "{run}");
    }
    office.call(&office.bob, "POST", &approve(&open), json!({})).await.expect(403);
    office.call(&office.bob, "POST", &approve(&named), json!({})).await.expect(200);

    // Their own workflows count as their team's.
    office.limit("ann", "team").await;
    office.limit("bob", "team").await;
    office.call(&office.bob, "POST", &approve(&open), json!({})).await.expect(403);
    // A link says nothing about who opened it.
    office.call(&office.ann, "GET", &format!("/callbacks/{open}/approve"), json!({})).await.expect(403);
    office.call(&office.ann, "POST", &approve(&open), json!({})).await.expect(200);
}

/// Two approvals at once, `a` of `first` and `b` of nobody in particular, in a
/// workflow of which one run executes at a time.
pub fn asks_twice(id: &str, first: &str) -> Value {
    let ask = |id: &str, approvers: Value| json!({ "id": id, "type": "human_approval", "message": "Go?", "approvers": approvers, "next": "both" });
    json!({ "id": id, "name": id, "visibility": "public", "max_concurrency": 1, "steps": [
        { "id": "fan", "type": "parallel", "targets": ["a", "b"] },
        ask("a", json!([first])), ask("b", json!([])), { "id": "both", "type": "join" },
    ]})
}

/// Another run takes the only slot of `workflow`.
pub async fn occupy(leases: &dyn LeaseStore, workflow: &str) {
    let ttl = std::time::Duration::from_secs(60);
    leases.acquire(&format!("workflow:{workflow}"), "other", 1, ttl, chrono::Utc::now()).await.unwrap();
}

/// The first answer is in and the run queues to go on: what is asked now is
/// the second, which is not Bob's.
#[tokio::test]
async fn an_approver_of_the_first_step_does_not_decide_the_second() {
    let office = Office::new().await;
    office.limit("bob", "personal").await;
    let run = office.run(asks_twice("two", "bob")).await;
    let leases = office.guarded.api.app.services.store.leases();
    occupy(&*leases, "two").await;
    let of = |what: &str| format!("/workflows/runs/{run}/{what}");
    office.call(&office.bob, "POST", &of("approve"), json!({})).await.expect(200);
    for path in [of("approve"), of("reject"), format!("/callbacks/{run}/approve"), format!("/callbacks/{run}/reject")] {
        office.call(&office.bob, "POST", &path, json!({})).await.expect(403);
    }
    office.call(&office.ann, "POST", &of("approve"), json!({})).await.expect(200);
    leases.release("workflow:two", "other").await.unwrap();
    office.until(&run, "completed").await;
}

#[tokio::test]
async fn cases_are_there_for_those_who_may_answer_them() {
    let office = Office::new().await;
    let step = json!({ "id": "wipe", "type": "human_approval", "message": "x", "approvers": ["bob"] });
    for (id, steps) in [("open", json!([])), ("named", json!([step]))] {
        let workflow = json!({ "id": id, "name": id, "steps": steps, "visibility": "public" });
        office.call(&office.ann, "POST", "/workflows", workflow).await.expect(201);
    }
    let mut cases = Vec::new();
    for workflow in ["open", "named"] {
        let case = NewCase {
            workflow_id: workflow.into(),
            step_id: Some("wipe".into()),
            source: "shop".into(),
            operation: "wipe".into(),
            ..NewCase::default()
        };
        cases.push(office.guarded.api.app.services.approvals.open(case).await.unwrap().id);
    }
    let listed = async |token: &str| -> Vec<Value> {
        let found = office.call(token, "GET", "/approvals?view=summary", json!({})).await.expect(200);
        assert_eq!(found["total"], found["items"].as_array().unwrap().len());
        found["items"].as_array().unwrap().iter().map(|case| case["workflow_id"].clone()).collect()
    };
    assert_eq!(listed(&office.bob).await.len(), 2);
    office.limit("bob", "personal").await;
    assert_eq!(listed(&office.bob).await, [json!("named")]);
    assert_eq!(office.count(&office.bob).await.0, 1);
    let of = |case: &str, what: &str| format!("/approvals/{case}{what}");
    office.call(&office.bob, "GET", &of(&cases[0], ""), json!({})).await.expect(404);
    let yes = json!({ "approved": true });
    office.call(&office.bob, "POST", &of(&cases[0], "/decide"), yes.clone()).await.expect(404);
    office.call(&office.bob, "POST", &of(&cases[1], "/decide"), yes).await.expect(200);
    let history = "/approvals/history?datasource_id=shop&operation=wipe&workflow_id=";
    office.call(&office.bob, "GET", &format!("{history}open"), json!({})).await.expect(404);
    office.call(&office.bob, "GET", &format!("{history}named"), json!({})).await.expect(200);
    office.limit("bob", "none").await;
    assert_eq!(listed(&office.bob).await, Vec::<Value>::new());
    office.limit("ann", "team").await;
    assert_eq!(listed(&office.ann).await.len(), 2);
}

#[tokio::test]
async fn somebody_limited_cannot_name_themselves() {
    let office = Office::new().await;
    let workflow = |approvers: Value| json!({ "id": "w", "name": "w", "steps": [], "approvers": approvers });
    office.call(&office.bob, "POST", "/workflows", workflow(json!(["ann"]))).await.expect(201);
    office.limit("bob", "personal").await;
    office.call(&office.bob, "PUT", "/workflows/w", workflow(json!(["ann", "bob"]))).await.expect(403);
    let kept = office.call(&office.bob, "PUT", "/workflows/w", json!({ "name": "w2", "steps": [] })).await.expect(200);
    assert_eq!(kept["approvers"], json!(["ann"]));
}
