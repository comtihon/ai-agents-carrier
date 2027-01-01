//! The ledger and what it tells to whom, on the in-memory store.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;

use carrier_auth::access::Catalog;
use carrier_auth::directory::{Directory, Team, User};
use carrier_core::model::{
    AgentDefinition, Caller, Permission, Run, RunKind, RunStatus, StepStatus, Subject, TeamRole, WorkflowDefinition,
};
use carrier_core::ports::{MaintenanceJob, RunListener, UsageCount, UsageKey, UsageKind, UsageLog, UsageRecord};
use carrier_core::{json, Error, Object, Value};
use carrier_store::Store;
use carrier_usage::{
    ActiveAgent, Ledger, Period, Question, RunUsage, Spender, SpentOn, Statistics, UsageSweep, UsedKind,
};
use chrono::{TimeDelta, Utc};

struct World {
    store: Store,
    ledger: Arc<Ledger>,
    statistics: Statistics,
}

const WEEK: Question = Question { period: Period::Week, include_system: true };

fn person(id: &str, team: Option<(&str, TeamRole)>, is_super_admin: bool) -> Caller {
    let team = team.map(|(team, role)| (team.to_owned(), role));
    let subject = Subject {
        id: id.into(),
        name: None,
        email: None,
        is_super_admin,
        team,
        roles: Default::default(),
        approvals: Default::default(),
    };
    Caller::User { subject, permissions: [Permission::Read].into() }
}

fn admin() -> Caller {
    person("root", None, true)
}

fn anna() -> Caller {
    person("anna", Some(("t", TeamRole::Member)), false)
}

async fn world() -> World {
    let store = Store::memory();
    let ledger = Arc::new(Ledger::new(store.repository(), store.repository(), store.key_values()));
    let directory = Arc::new(Directory::new(store.repository(), store.repository()));
    let catalog = Catalog::new(Some(Arc::clone(&directory)))
        .with::<WorkflowDefinition>(store.repository())
        .with::<AgentDefinition>(store.repository());
    let workflow = |id: &str, scope: Value| {
        let mut definition = json!({
            "id": id, "name": format!("The {id}"),
            "steps": [{"id": "s", "type": "agent", "agent_id": "coder"}],
        });
        definition.as_object_mut().unwrap().extend(scope.as_object().unwrap().clone());
        serde_json::from_value::<WorkflowDefinition>(definition).unwrap()
    };
    let workflows = store.repository();
    for definition in [
        workflow("open", json!({"visibility": "public"})),
        workflow("ours", json!({"visibility": "team", "team_id": "t", "owner_id": "bert"})),
        workflow("secret", json!({"visibility": "private", "owner_id": "bert"})),
        workflow("system", json!({"visibility": "public", "integration": "system"})),
    ] {
        workflows.put(&definition).await.unwrap();
    }
    for (id, owner) in [("coder", None), ("hidden", Some("bert"))] {
        let visibility = if owner.is_some() { "private" } else { "public" };
        let agent = json!({"id": id, "name": id, "visibility": visibility, "owner_id": owner});
        store.repository().put(&serde_json::from_value::<AgentDefinition>(agent).unwrap()).await.unwrap();
    }
    store.repository().put(&Team { id: "t".into(), name: "Team".into(), created_at: Utc::now() }).await.unwrap();
    for (sub, role) in [("anna", "member"), ("bert", "admin")] {
        let user = json!({"id": sub, "name": sub, "team_id": "t", "team_role": role});
        store.repository().put(&serde_json::from_value::<User>(user).unwrap()).await.unwrap();
    }
    let statistics = Statistics::new(Arc::clone(&ledger), Arc::new(catalog), directory);
    World { store, ledger, statistics }
}

fn some(id: &str) -> Option<String> {
    Some(id.to_owned())
}

fn tokens(n: i64) -> UsageCount {
    UsageCount { input_tokens: n, cached_input_tokens: n / 2, output_tokens: 1, ..UsageCount::once() }
}

impl World {
    async fn agent(&self, workflow: &str, agent: &str, n: i64) {
        let key = UsageKey {
            kind: UsageKind::Agent,
            workflow_id: some(workflow),
            agent_id: some(agent),
            runtime: some("docker"),
            outcome: some("succeeded"),
            ..UsageKey::default()
        };
        self.ledger.record(UsageRecord::now(key, tokens(n))).await;
    }
}

fn run(id: &str, workflow: &str, status: RunStatus, used: i64) -> Run {
    let mut run = Run::new(id, workflow, "");
    run.status = status;
    run.started_by = some("bert");
    run.workflow_definition = Some(json!({"visibility": "team", "team_id": "t"}));
    run.trace_data.insert("token_usage".into(), json!({"input_tokens": used, "output_tokens": 0}));
    run
}

fn ids(answer: &Object, list: &str) -> Vec<String> {
    let rows = answer[list].as_array().unwrap().iter();
    rows.map(|row| row["id"].as_str().unwrap().to_owned()).collect()
}

#[tokio::test]
async fn nobody_learns_of_what_they_may_not_see() {
    let world = world().await;
    for (workflow, agent, n) in [
        ("open", "coder", 10),
        ("ours", "hidden", 100),
        ("secret", "coder", 1000),
        ("system", "coder", 10_000),
        ("deleted", "coder", 100_000),
    ] {
        world.agent(workflow, agent, n).await;
    }
    let active = [
        ActiveAgent { workflow_id: "open".into(), agent_id: "coder".into() },
        ActiveAgent { workflow_id: "secret".into(), agent_id: "coder".into() },
    ];
    let answer = world.statistics.agents(&anna(), WEEK, &active).await.unwrap();
    // The hidden agent worked for a workflow she sees: in the total, unnamed.
    assert_eq!(answer["tokens"]["total"], 112);
    assert_eq!(ids(&answer, "agents"), ["coder"]);
    assert_eq!(answer["agents"][0]["tokens"], json!({"input": 10, "cached_input": 5, "output": 1, "total": 11}));
    assert_eq!((&answer["active_now"], &answer["agents"][0]["workflows"]), (&json!(1), &json!(2)));
    assert_eq!(answer["include_system"], false);
    assert!(answer["recorded_since"].is_string());

    let everything = world.statistics.agents(&admin(), WEEK, &active).await.unwrap();
    assert_eq!(everything["tokens"]["total"], 111_115);
    assert_eq!(ids(&everything, "agents"), ["coder", "hidden"]);
    let without = Question { include_system: false, ..WEEK };
    let without = world.statistics.agents(&admin(), without, &active).await.unwrap();
    assert_eq!(without["tokens"]["total"], 101_114);
}

#[tokio::test]
async fn a_run_counts_once_with_its_last_outcome() {
    let world = world().await;
    let counts = RunUsage::new(Arc::clone(&world.ledger));
    counts.ended(&run("1", "ours", RunStatus::Failed, 5)).await.unwrap();
    counts.ended(&run("1", "ours", RunStatus::Failed, 5)).await.unwrap();
    counts.ended(&run("2", "secret", RunStatus::Completed, 50)).await.unwrap();
    let job = Run { kind: RunKind::Job, ..run("3", "ours", RunStatus::Completed, 1) };
    counts.ended(&job).await.unwrap();
    // A call outside any run is not one of the runs'.
    let aside = UsageKey { kind: UsageKind::Llm, user_id: some("bert"), ..UsageKey::default() };
    world.ledger.record(UsageRecord::now(aside, tokens(500))).await;
    let seen = |answer: &Object| (answer["totals"]["succeeded"].clone(), answer["totals"]["failed"].clone());
    let answer = world.statistics.runs(&anna(), WEEK, 10, &["ours".into(), "secret".into()]).await.unwrap();
    assert_eq!((seen(&answer), &answer["active_now"]), ((json!(0), json!(1)), &json!(1)));
    assert_eq!(answer["tokens"]["total"], 5);

    // Retried: its tokens are those of both attempts.
    counts.ended(&run("1", "ours", RunStatus::Completed, 12)).await.unwrap();
    let answer = world.statistics.runs(&anna(), WEEK, 10, &[]).await.unwrap();
    assert_eq!(seen(&answer), (json!(1), json!(0)));
    assert_eq!(answer["tokens_by_workflow"][0]["tokens"]["total"], 12);
    assert_eq!(answer["tokens_by_workflow"][0]["runs"], 1);
    let series = answer["series"].as_array().unwrap();
    assert_eq!(series.len(), 8);
    assert_eq!(series.iter().filter_map(|day| day["succeeded"].as_i64()).sum::<i64>(), 1);
    let day = Question { period: Period::Day, ..WEEK };
    let answer = world.statistics.runs(&anna(), day, 10, &[]).await.unwrap();
    assert_eq!((&answer["bucket"], seen(&answer)), (&json!("hour"), (json!(1), json!(0))));
}

/// Ignored failures were counted as failures once: such a run, run again, is
/// taken back from where it was counted.
#[tokio::test]
async fn a_run_with_ignored_failures_succeeded() {
    let world = world().await;
    let counts = RunUsage::new(Arc::clone(&world.ledger));
    let mut ignored = run("1", "open", RunStatus::Completed, 5);
    ignored.step_statuses.insert("s".into(), StepStatus::Failed);
    let seen = async || {
        let answer = world.statistics.runs(&admin(), WEEK, 10, &[]).await.unwrap();
        (answer["totals"]["succeeded"].clone(), answer["totals"]["failed"].clone())
    };
    counts.ended(&ignored).await.unwrap();
    assert_eq!(seen().await, (json!(1), json!(0)));

    counts.ended(&run("2", "open", RunStatus::Failed, 5)).await.unwrap();
    assert_eq!(seen().await, (json!(1), json!(1)));
    counts.ended(&Run { id: "2".into(), ..ignored }).await.unwrap();
    assert_eq!(seen().await, (json!(2), json!(0)));
}

#[tokio::test]
async fn runs_from_before_are_counted_once() {
    let world = world().await;
    let runs = world.store.runs();
    let mut old = run("old", "open", RunStatus::Completed, 0);
    old.created_at -= TimeDelta::days(40);
    for run in [run("a", "open", RunStatus::Completed, 7), run("b", "open", RunStatus::Failed, 7), old] {
        runs.create(&run).await.unwrap();
    }
    let counts = RunUsage::new(Arc::clone(&world.ledger));
    counts.ended(&run("a", "open", RunStatus::Completed, 7)).await.unwrap();
    let sweep = UsageSweep::new(Arc::clone(&world.ledger), world.store.runs());
    for _ in 0..2 {
        sweep.run(Object::new()).await.unwrap();
    }
    let answer = world.statistics.runs(&admin(), Question { period: Period::Month, ..WEEK }, 10, &[]).await.unwrap();
    assert_eq!((&answer["totals"]["runs"], &answer["totals"]["failed"]), (&json!(2), &json!(1)));
    assert!(answer["runs_since"].as_str() < answer["recorded_since"].as_str());
    // Deleting runs takes nothing away.
    runs.delete("b").await.unwrap();
    let answer = world.statistics.runs(&admin(), WEEK, 10, &[]).await.unwrap();
    assert_eq!(answer["totals"]["runs"], 2);
}

#[tokio::test]
async fn old_counters_are_deleted_and_the_last_use_stays() {
    let world = world().await;
    for days in [0, 40, 500] {
        let key = UsageKey { kind: UsageKind::Script, script_id: some("s"), ..UsageKey::default() };
        let at = Utc::now() - TimeDelta::days(days);
        let record = UsageRecord { at, ..UsageRecord::now(key, UsageCount::once()) };
        world.ledger.record(record).await;
    }
    let buckets = world.store.repository::<carrier_usage::UsageBucket>();
    assert_eq!(buckets.list().await.unwrap().len(), 6);
    let sweep = UsageSweep::new(Arc::clone(&world.ledger), world.store.runs());
    // The hours of 40 days ago, and the day of 500 days ago.
    assert_eq!(sweep.run(Object::new()).await.unwrap()["deleted"], 2);
    assert!(world.ledger.last_used(UsedKind::Script).await.unwrap().contains_key("s"));
    assert!(world.ledger.last_used(UsedKind::Agent).await.unwrap().is_empty());
}

#[tokio::test]
async fn what_a_person_and_a_team_spent_adds_up() {
    let world = world().await;
    let used = |kind, user: &str, team: &str, n| {
        let key = UsageKey { kind, user_id: some(user), team_id: some(team), ..UsageKey::default() };
        UsageRecord::now(key, UsageCount { input_tokens: n, ..UsageCount::once() })
    };
    let records = [
        used(UsageKind::Chat, "anna", "t", 5),
        used(UsageKind::Chat, "anna", "t", 6),
        used(UsageKind::Agent, "anna", "t", 100),
        used(UsageKind::Chat, "bert", "t", 1000),
        used(UsageKind::Chat, "carl", "u", 10_000),
    ];
    futures::future::join_all(records.map(|record| world.ledger.record(record))).await;
    let since = carrier_usage::month_start(Utc::now());
    let (anna, team) = (Spender::User("anna".into()), Spender::Team("t".into()));
    let spent = |by, on| {
        let ledger = &world.ledger;
        async move { ledger.spent(by, on, since).await.unwrap().total }
    };
    assert_eq!(spent(&anna, SpentOn::Chat).await, 11);
    assert_eq!(spent(&anna, SpentOn::Everything).await, 111);
    assert_eq!(spent(&team, SpentOn::Chat).await, 1011);
    // A message that comes again is the same message.
    for _ in 0..2 {
        world.ledger.record(used(UsageKind::Chat, "anna", "t", 1).once("m")).await;
    }
    assert_eq!(spent(&anna, SpentOn::Chat).await, 12);
    assert!(world.store.key_values().keys("usage:once").await.unwrap().len() == 1);
}

#[tokio::test]
async fn people_are_shown_to_those_who_manage_them() {
    let world = world().await;
    let counts = RunUsage::new(Arc::clone(&world.ledger));
    counts.ended(&run("1", "ours", RunStatus::Completed, 5)).await.unwrap();
    counts.ended(&run("2", "secret", RunStatus::Completed, 50)).await.unwrap();
    let chat = UsageKey { kind: UsageKind::Chat, user_id: some("anna"), team_id: some("t"), ..UsageKey::default() };
    world.ledger.record(UsageRecord::now(chat, tokens(9))).await;
    let team = |caller: Caller| {
        let statistics = &world.statistics;
        async move { statistics.team(&caller, WEEK, "t", &[vec!["ours".into()], vec!["secret".into()]]).await }
    };
    let answer = team(anna()).await.unwrap();
    assert_eq!((&answer["people"], &answer["can_see_people"]), (&json!(null), &json!(false)));
    assert_eq!(answer["counts"]["workflows"], 1);
    assert_eq!(answer["counts"]["events"], 1);
    assert_eq!(answer["counts"]["members"], 2);
    assert_eq!((&answer["runs"]["runs"], &answer["tokens"]["total"]), (&json!(1), &json!(15)));
    assert_eq!(ids(&answer, "workflows"), ["ours"]);

    let answer = team(person("other", Some(("t", TeamRole::Admin)), false)).await.unwrap();
    let people = answer["people"].as_array().unwrap();
    assert_eq!((&people[0]["sub"], &people[0]["chat_tokens"]["total"]), (&json!("anna"), &json!(10)));
    // Not the run of a workflow this admin cannot see.
    assert_eq!((&people[1]["sub"], &people[1]["runs"]), (&json!("bert"), &json!(1)));
    assert_eq!(team(admin()).await.unwrap()["people"][0]["sub"], "bert");
    for stranger in [person("x", Some(("u", TeamRole::Admin)), false), person("y", None, false)] {
        assert!(matches!(team(stranger).await, Err(Error::NotFound(_))));
    }
}

#[tokio::test]
async fn a_pool_is_one_row_and_the_rows_add_up() {
    let world = world().await;
    let used = |runtime: &str, pool: Option<&str>, runner: Option<&str>, member: Option<&str>, n| {
        let owned = |id: Option<&str>| id.map(str::to_owned);
        let key = UsageKey {
            kind: UsageKind::Agent,
            workflow_id: some("open"),
            agent_id: some("coder"),
            runtime: some(runtime),
            pool_id: owned(pool),
            runner_id: owned(runner),
            member_id: owned(member),
            ..UsageKey::default()
        };
        UsageRecord::now(key, UsageCount { runs: 1, input_tokens: n, ..UsageCount::once() })
    };
    for record in [
        used("docker", None, None, None, 1),
        used("runner", None, Some("box"), None, 10),
        used("pool", Some("p"), Some("box"), Some("coder"), 100),
        used("pool", Some("p"), Some("far"), Some("hidden"), 1000),
    ] {
        world.ledger.record(record).await;
    }
    // Machines and pools are not in this catalog, so they count as deleted.
    let answer = world.statistics.runtimes(&admin(), WEEK).await.unwrap();
    let rows = answer["runtimes"].as_array().unwrap();
    let keys: Vec<_> = rows.iter().map(|row| row["key"].as_str().unwrap()).collect();
    assert_eq!(keys, ["pool:p", "runner:box", "docker"]);
    assert_eq!(rows.iter().map(|row| row["tokens"]["total"].as_i64().unwrap()).sum::<i64>(), 1111);
    let members = rows[0]["members"].as_array().unwrap();
    assert_eq!(members.iter().map(|m| m["tokens"]["total"].as_i64().unwrap()).collect::<Vec<_>>(), [1000, 100]);
    assert_eq!((&rows[1]["tokens"]["total"], &rows[1]["via_pools"]["tokens"]["total"]), (&json!(10), &json!(100)));

    let answer = world.statistics.runtimes(&anna(), WEEK).await.unwrap();
    assert_eq!(answer["runtimes"].as_array().unwrap().len(), 1, "only the part of the deployment");
    let usage = world.statistics.runtime_usage(&anna(), WEEK, "docker").await.unwrap();
    assert_eq!(ids(&usage, "workflows"), ["open"]);
    for key in ["pool:p", "runner:box", "runner:none", "nonsense"] {
        assert!(matches!(world.statistics.runtime_usage(&anna(), WEEK, key).await, Err(Error::NotFound(_))), "{key}");
    }
}
