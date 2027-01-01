//! Jobs done by carrier's own agent layer, down to a scripted runtime.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use carrier_agents::acp::granted::MachineAccess;
use carrier_agents::acp::Restart;
use carrier_agents::concurrency::Slots;
use carrier_agents::inbox::Inbox;
use carrier_agents::limits::LimitPolicy;
use carrier_agents::model::{AgentTaskRecord, Runner, TaskStatus};
use carrier_agents::outcome::Judge;
use carrier_agents::ports::{BrokerAccess, GitHubTokens, GitServer, GitServers, GrantScope, Grants, SharedMemory};
use carrier_agents::runners::RunnerHub;
use carrier_agents::runtimes::{Desk, LaunchOptions, Runtimes};
use carrier_agents::setup::access::Permissions;
use carrier_agents::step::{AgentExecutor, Provisions};
use carrier_core::model::{BrainAccess, GitAccess, RunStatus, RuntimeKind};
use carrier_core::ports::{
    AgentOutput, AgentRuntime, AgentTask, Launched, Repository, ScriptWorkspace, SecretSource, TopicPolicy, Usage,
    WorkspaceArchives,
};
use carrier_core::{json, Error, Result, Value};
use carrier_dynamic::DeployedAgents;
use carrier_steps::TopicPublisher;
use carrier_store::Store;
use tokio_util::sync::CancellationToken;

use crate::support::*;

/// Nothing an agent could be given.
struct Nothing;

#[async_trait]
impl Grants for Nothing {
    fn broker_active(&self) -> bool {
        false
    }
    async fn broker(&self, _: &GrantScope, _: &BrokerAccess) -> Result<String> {
        Err(Error::Unavailable("no broker".into()))
    }
    async fn data_sources(&self, _: &GrantScope, _: &BTreeMap<String, Vec<String>>) -> Result<Option<String>> {
        Ok(None)
    }
    async fn brain(&self, _: &GrantScope, _: BrainAccess, _: &[String]) -> Result<Option<String>> {
        Ok(None)
    }
    async fn callback(&self, _: &GrantScope) -> Result<Option<String>> {
        Ok(None)
    }
    async fn revoke_scope(&self, _: &str) -> Result<()> {
        Ok(())
    }
    async fn revoke_run(&self, _: &str) -> Result<()> {
        Ok(())
    }
}

#[async_trait]
impl WorkspaceArchives for Nothing {
    async fn sign(&self, _: &str, _: &str, _: &[String]) -> Result<ScriptWorkspace> {
        Err(Error::Unavailable("no signing key".into()))
    }
}

#[async_trait]
impl SecretSource for Nothing {
    async fn get(&self, _: &str) -> Result<Option<String>> {
        Ok(None)
    }
}

#[async_trait]
impl GitHubTokens for Nothing {
    async fn token(&self, _: Option<&[String]>, _: Option<&Permissions>) -> Result<Option<String>> {
        Ok(None)
    }
}

#[async_trait]
impl GitServers for Nothing {
    async fn server(&self, _: GitAccess) -> Result<Option<GitServer>> {
        Ok(None)
    }
}

#[async_trait]
impl SharedMemory for Nothing {
    async fn namespace(&self, _: Option<&str>) -> Result<Option<String>> {
        Ok(None)
    }
}

/// Ends launches as scripted, keeping the task records as runtimes do.
struct Runtime {
    ends: Mutex<VecDeque<Result<Launched>>>,
    tasks: Mutex<Vec<AgentTask>>,
    cleaned: Mutex<Vec<String>>,
    records: Arc<dyn Repository<AgentTaskRecord>>,
}

#[async_trait]
impl AgentRuntime for Runtime {
    fn kind(&self) -> RuntimeKind {
        RuntimeKind::Docker
    }

    async fn launch(&self, task: AgentTask, _: CancellationToken) -> Result<Launched> {
        let options: LaunchOptions = serde_json::from_value(Value::Object(task.options.clone())).unwrap();
        self.tasks.lock().unwrap().push(task);
        let end = self.ends.lock().unwrap().pop_front().unwrap();
        let mut record = self.records.get(&options.task_id).await.unwrap().unwrap();
        record.status = match &end {
            Ok(Launched::Finished(_)) => TaskStatus::Finished,
            Ok(Launched::Again { .. } | Launched::Detached { .. }) => return end,
            Ok(Launched::Question { .. }) | Err(Error::Exhausted(_)) => TaskStatus::Limited,
            Err(_) => TaskStatus::Failed,
        };
        self.records.put(&record).await.unwrap();
        end
    }

    async fn is_alive(&self, _: &str) -> bool {
        true
    }

    async fn cleanup(&self, run_id: &str) -> Result<()> {
        self.cleaned.lock().unwrap().push(run_id.into());
        Ok(())
    }
}

fn done(output: Value) -> Result<Launched> {
    let fields = output.as_object().unwrap().clone();
    Ok(Launched::Finished(AgentOutput { text: String::new(), fields, usage: Usage::default(), workspace: None }))
}

async fn world(ends: Vec<Result<Launched>>) -> (World, Arc<Runtime>) {
    let store = Store::memory();
    let runtime = Arc::new(Runtime {
        ends: Mutex::new(ends.into()),
        tasks: Mutex::default(),
        cleaned: Mutex::default(),
        records: store.repository(),
    });
    let runners: Arc<dyn Repository<Runner>> = store.repository();
    let desk = Desk {
        runs: store.runs(),
        tasks: store.repository(),
        slots: Slots::new(store.leases(), store.repository(), Arc::clone(&runners)),
        grants: Arc::new(Nothing),
        archives: Arc::new(Nothing),
        publisher: TopicPublisher::new(None, TopicPolicy::default()),
        inbox: Inbox::default(),
        limits: LimitPolicy::default(),
        machine_access: MachineAccess::default(),
        judge: Judge { llm: Arc::new(Models(Arc::default())), provider: None, model: None },
        values: store.key_values(),
        usage: Arc::new(carrier_core::ports::NoUsageLog),
    };
    let executor = AgentExecutor {
        desk,
        agents: store.repository(),
        runners: Arc::clone(&runners),
        hub: Arc::new(RunnerHub::new("a", runners, store.leases())),
        runtimes: Runtimes::new(vec![runtime.clone()]),
        provisions: Provisions {
            registry: Arc::default(),
            secrets: Arc::new(Nothing),
            github: Arc::new(Nothing),
            git: Arc::new(Nothing),
            memory: Arc::new(Nothing),
        },
    };
    let world = World::with_agents(store, "a", Arc::new(DeployedAgents { executor, cleanup: Vec::new() }));
    world.prepare().await;
    (world, runtime)
}

#[tokio::test]
async fn a_job_goes_through_waits_and_questions_to_its_output() {
    let session = json!({"session_id": "s-1", "agent_id": "coder"});
    let (world, runtime) = world(vec![
        Ok(Launched::Again { after: Duration::from_millis(1) }),
        Ok(Launched::Question { questions: vec!["which db?".into()], resume_from: session }),
        done(json!({"summary": "built", "head_sha": "abc"})),
        done(json!({"verdict": "pass"})),
    ])
    .await;
    world.model.will(add(&[code("a", &[]), check("test", &["a"])]));
    world.model.will(act("answer", "a", "postgres"));
    world.model.will(finish());
    let run = world.run(json!({})).await;
    completed(&run);
    assert_eq!(result(&run)["jobs"]["a"]["output"]["head_sha"], "abc");
    assert_eq!(result(&run)["jobs"]["test"]["output"]["verdict"], "pass");

    let tasks = runtime.tasks.lock().unwrap();
    let steps: Vec<&str> = tasks.iter().map(|t| t.step_id.as_str()).collect();
    assert_eq!(steps, ["a", "a", "a", "test"]);
    assert!(tasks[0].prompt.contains("do a") && !tasks[0].prompt.contains("postgres"));
    assert!(tasks[2].prompt.contains("postgres"), "{}", tasks[2].prompt);
    let ids = |n: usize| tasks[n].options["task_id"].clone();
    assert_eq!(ids(0), ids(1));
    assert_ne!(ids(1), ids(2));
    // Each attempt is a run of its own, whose servers are removed.
    let cleaned = runtime.cleaned.lock().unwrap();
    assert!([0, 2, 3].iter().all(|n| cleaned.contains(&tasks[*n].run_id)));
}

/// The coordinator's own words do not mention it.
#[tokio::test]
async fn why_an_attempt_failed_is_in_the_prompt_of_the_next_and_of_a_new_job() {
    let advice = "do not repeat the same heavy command";
    let detail = "runner rnr-1: unknown connection c1".to_owned();
    let error = format!("[step 'a'] agent 'coder': {}", Restart { certain: true, detail });
    let lost = || Err(Error::Unavailable(error.clone()));
    let built = || done(json!({"summary": "built"}));
    let (world, runtime) = world(vec![lost(), lost(), built(), built()]).await;
    world.model.will(add(&[code("a", &[])]));
    world.model.will(json!([add(&[code("b", &[]), research("c", &["b"])]), act("remove", "a", "b does it")]));
    world.model.will(finish());
    completed(&world.run(json!({"limits": {"max_retries": 1}})).await);

    assert!(world.model.prompt(1).contains(advice), "{}", world.model.prompt(1));
    let tasks = runtime.tasks.lock().unwrap();
    let told: Vec<_> = tasks.iter().map(|t| (t.step_id.as_str(), t.prompt.contains(advice))).collect();
    assert_eq!(told, [("a", false), ("a", true), ("b", true), ("c", false)]);
}

#[tokio::test]
async fn an_agent_out_of_quota_parks_the_run_and_a_broken_one_is_retried() {
    let exhausted = Err(Error::Exhausted("You've hit your usage limit".into()));
    let broken = Err(Error::Upstream("the container exited".into()));
    let (world, runtime) = world(vec![broken, exhausted, done(json!({"summary": "built"}))]).await;
    let run = world.run(json!({"plan": [code("a", &[])]})).await;
    assert_eq!(run.status, RunStatus::WaitingQuota, "{:?}", run.state.get("error"));
    assert_eq!(run.pause.as_ref().unwrap().key.as_deref(), Some("agent:coder"));
    world.releases().resume_now("agent:coder").await.unwrap();
    let run = world.settled(&run.id).await;
    completed(&run);
    assert_eq!(reasons(&run, "a"), ["initial", "retry", "resume"]);
    assert_eq!(runtime.tasks.lock().unwrap().len(), 3);
}
