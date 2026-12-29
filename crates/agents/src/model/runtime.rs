use carrier_core::model::{Document, RuntimeKind};
use carrier_core::{Object, Value};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    #[default]
    #[serde(alias = "pending", alias = "running")]
    Working,
    Finished,
    Failed,
    /// Stopped on a usage limit or for an answer; another attempt goes on from
    /// its checkpoint.
    Limited,
}

/// What it takes to attach to an ACP turn that is still running. The proxy
/// token of an agent carrier dials is not here: its host has it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentSession {
    /// Set for an agent carrier dials.
    pub agent_url: Option<String>,
    /// Set for an agent on a connected machine.
    pub runner_id: Option<String>,
    pub acp_agent: Option<String>,
    pub connection_id: Option<String>,
    pub session_id: String,
    pub prompt_id: Option<i64>,
    pub next_id: i64,
    /// Where the run's workspace archive is.
    pub workspace_uri: Option<String>,
    pub cwd: Option<String>,
}

/// What a task waits for before its agent can work.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WaitKind {
    /// A place among the runs that may use the runtime at once.
    Slot,
    /// Its machine is offline.
    Machine,
    /// Its machine is connected, but to another replica.
    Elsewhere,
    /// Any member of its pool.
    Pool,
}

/// A wait that outlives the process: each look at it goes on from here.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TaskWait {
    pub kind: WaitKind,
    pub since: DateTime<Utc>,
    /// The note on the run as last written.
    #[serde(default)]
    pub shown: Value,
}

/// How far a task got in finding a member of its runtime pool.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PoolProgress {
    /// The member agent the task was given to.
    pub member: Option<String>,
    /// The member it was thrown off last.
    pub lost: Option<String>,
    /// Members found out of quota.
    pub spent: Vec<String>,
}

/// One attempt of an agent at a step. Its id does not come from the step's
/// visit: a retried run counts its visits anew.
/// Holds no `agent_config`: that one has credentials in it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentTaskRecord {
    pub id: String,
    pub run_id: String,
    pub step_id: String,
    pub agent_id: String,
    /// The step's visit this attempt belongs to.
    pub visit: u32,
    pub agent_url: Option<String>,
    pub status: TaskStatus,
    pub input: Object,
    /// Final outputs and progress an HTTP agent delivered.
    pub outputs: Vec<Value>,
    /// How often an agent that lost the task was given it again.
    pub loop_count: u32,
    /// The ACP turn in progress.
    #[serde(deserialize_with = "lenient")]
    pub acp: Option<AgentSession>,
    /// `on_start_publish` was sent.
    pub announced: bool,
    /// The last of `slots`. Versions that know one slot per task free this one.
    pub slot: Option<String>,
    /// The concurrency keys whose slots the task holds or queues for.
    pub slots: Vec<String>,
    pub wait: Option<TaskWait>,
    pub pool: PoolProgress,
    /// The server that has the HTTP task, by its host's name for it. Taken
    /// away when the server is given back, so that this happens once.
    pub server: Option<String>,
    /// Where a server was, or was about to be, started for the task. `None`
    /// with an address: another version started it.
    pub host: Option<RuntimeKind>,
    /// The run ended and its servers were removed.
    pub cleaned: bool,
    /// The server was, or was about to be, given the task.
    pub handed_over: bool,
    /// Failed polls in a row.
    pub unreachable: u32,
    /// The step has acted on how the attempt ended: only an execution cut off
    /// right then may read its result again.
    pub closed: bool,
    pub created_at: Option<DateTime<Utc>>,
    pub updated_at: Option<DateTime<Utc>>,
}

impl AgentTaskRecord {
    /// The concurrency keys that may know this task.
    pub fn slot_keys(&self) -> impl Iterator<Item = &String> {
        self.slots.iter().chain(self.slot.iter().filter(|slot| !self.slots.contains(slot)))
    }

    /// Whether a server in `kind` may exist because of this task.
    pub fn may_occupy(&self, kind: RuntimeKind) -> bool {
        if self.cleaned {
            return false;
        }
        let dialled = || self.agent_url.is_some() || self.acp.as_ref().is_some_and(|acp| acp.agent_url.is_some());
        self.host.map_or_else(dialled, |host| host == kind)
    }
}

/// A session another version wrote in a form we cannot attach to is none.
fn lenient<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<AgentSession>, D::Error> {
    Ok(AgentSession::deserialize(Value::deserialize(d)?).ok().filter(|s| !s.session_id.is_empty()))
}

impl Document for AgentTaskRecord {
    const COLLECTION: &'static str = "agent_tasks";
    const KIND: &'static str = "agent task";
    fn id(&self) -> &str {
        &self.id
    }
}

/// A pod kept running for the next step of its run that uses the same agent.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WarmPod {
    /// `{run}|{agent}|{release}`; `{run}|{agent}` from other versions.
    pub id: String,
    pub agent_url: String,
    pub release_name: String,
    pub created_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
}

impl WarmPod {
    /// Parallel steps of a run may each leave a pod of the same agent.
    pub fn key(run_id: &str, agent_id: &str, release: &str) -> String {
        format!("{run_id}|{agent_id}|{release}")
    }

    /// Whether it served `agent_id` in run `run_id`.
    pub fn serves(&self, run_id: &str, agent_id: &str) -> bool {
        let rest = self.id.strip_prefix(run_id).and_then(|r| r.strip_prefix('|'));
        let rest = rest.and_then(|r| r.strip_prefix(agent_id));
        rest.is_some_and(|r| r.is_empty() || r.starts_with('|'))
    }

    pub fn run_id(&self) -> &str {
        self.id.split_once('|').map_or("", |(run, _)| run)
    }
}

impl Document for WarmPod {
    const COLLECTION: &'static str = "warm_pods";
    const KIND: &'static str = "warm pod";
    fn id(&self) -> &str {
        &self.id
    }
}

/// A volume shared by the pods of a run, deleted when it expires.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PvcLease {
    /// The claim's name.
    pub id: String,
    pub namespace: String,
    pub run_id: String,
    pub expires_at: DateTime<Utc>,
    pub created_at: DateTime<Utc>,
}

impl Document for PvcLease {
    const COLLECTION: &'static str = "pvc_leases";
    const KIND: &'static str = "volume lease";
    fn id(&self) -> &str {
        &self.id
    }
}
