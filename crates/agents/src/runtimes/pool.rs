use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use carrier_core::model::RuntimeKind;
use carrier_core::ports::{AgentRuntime, AgentTask, Launched};
use carrier_core::{json, Error, Result};
use tokio_util::sync::CancellationToken;

use super::runner::seconds;
use super::{Assignment, Desk, RunnerRuntime, LOOK_FOR_MACHINE};
use crate::model::{TaskStatus, WaitKind};
use crate::pools::{self, Choice, Patience, RuntimePools, Waiting};

const LOOK_FOR_MEMBERS: Duration = Duration::from_secs(5);

/// How deep runs may be nested; ends a cycle of parents.
const MAX_DEPTH: usize = 10;

/// Defaults of `agent_input.pool_grace_s` and `pool_wait_s`.
#[derive(Debug, Clone, Copy)]
pub struct PoolTimes {
    /// A run waits this long for its own machine before it moves on.
    pub grace: Duration,
    /// How long to wait for any member; `None` = until one comes online.
    pub wait: Option<Duration>,
}

/// Agents on whichever member of a runtime pool the run got. The pool agent
/// keeps its prompt and tools; the member supplies the machine.
pub struct PoolRuntime {
    desk: Desk,
    pools: Arc<RuntimePools>,
    runner: Arc<RunnerRuntime>,
    times: PoolTimes,
}

impl PoolRuntime {
    pub fn new(desk: Desk, pools: Arc<RuntimePools>, runner: Arc<RunnerRuntime>, times: PoolTimes) -> Self {
        Self { desk, pools, runner, times }
    }

    /// Jobs and sub-workflows are part of the run that started them, and keep
    /// its member.
    async fn root_run(&self, run_id: &str) -> String {
        let mut root = run_id.to_owned();
        for _ in 0..MAX_DEPTH {
            let run = self.desk.runs.get(&root).await.ok().flatten();
            match run.and_then(|run| run.parent_run_id).filter(|parent| !parent.is_empty() && *parent != root) {
                Some(parent) => root = parent,
                None => break,
            }
        }
        root
    }

    /// The member that does the task, or the wait for one.
    async fn member(&self, job: &Assignment) -> Result<Found> {
        let task = &job.task;
        let pool_id = task.agent.pool_id.as_deref().filter(|p| !p.is_empty()).ok_or_else(|| {
            let (step, agent) = (&task.step_id, &task.agent.id);
            Error::Invalid(format!("[step '{step}'] agent '{agent}' has runtime 'pool' but no pool_id"))
        })?;
        let record = self.desk.record(job).await?;
        if let Some(id) = &record.pool.member {
            if let Some(given) = self.pools.given(pool_id, id).await? {
                return Ok(Found::Member(Box::new(given)));
            }
        }
        let own_wait = task.agent.agent_input.get("pool_wait_s").is_some_and(|w| !w.is_null());
        let patience = Patience {
            grace: self.grace(task),
            // An explicit 0 waits for ever.
            wait: if own_wait { seconds(task, "pool_wait_s") } else { self.times.wait },
        };
        let waiting = match &record.wait {
            Some(wait) if wait.kind == WaitKind::Machine => Waiting::ForOwn(wait.since),
            Some(wait) if wait.kind == WaitKind::Pool => Waiting::ForAny(wait.since),
            _ => Waiting::No,
        };
        let root = self.root_run(&task.run_id).await;
        match self.pools.assign(pool_id, &root, record.pool.lost.as_deref(), patience, waiting).await? {
            Choice::Member(given) => {
                self.desk.waited(job).await?;
                let (name, machine) = (&given.member.agent.name, given.member.runner.title());
                job.notes.add(format!("runtime pool: running on '{name}' (machine '{machine}')")).await;
                let id = &given.member.agent.id;
                self.desk.update(job, |record| record.pool.member = Some(id.clone())).await?;
                Ok(Found::Member(given))
            }
            Choice::WaitForOwn(runner) => {
                let line = format!("waiting for machine '{}' to come online", runner.title());
                let shown = json!({ "runner_id": runner.id, "runner_name": runner.title() });
                self.desk.wait(job, WaitKind::Machine, &line, shown).await?;
                Ok(Found::Later(LOOK_FOR_MACHINE))
            }
            Choice::WaitForAny { pool, elsewhere } => {
                let mut line = format!("waiting for a member of runtime pool '{}' to come online", pool.title());
                let wait = patience.wait.map(|w| w.as_secs());
                let mut shown = json!({ "pool_id": pool.id, "pool_name": pool.title(), "wait_s": wait });
                if elsewhere {
                    let why = "members are connected to another carrier replica";
                    line = format!("{line} ({why}; run one carrier replica for agents on machines)");
                    shown["reason"] = why.into();
                }
                self.desk.wait(job, WaitKind::Pool, &line, shown).await?;
                Ok(Found::Later(LOOK_FOR_MEMBERS))
            }
        }
    }

    fn grace(&self, task: &AgentTask) -> Duration {
        seconds(task, "pool_grace_s").unwrap_or(self.times.grace)
    }

    /// Take the task off a member that failed, if another one may do it; else
    /// the error stands.
    async fn move_on(&self, job: &Assignment, from: &pools::Assignment, error: Error) -> Result<()> {
        let member = &from.member;
        let (name, machine) = (&member.agent.name, member.runner.title());
        let mut progress = self.desk.record(job).await?.pool;
        let account = match &error {
            Error::Exhausted(_) => Some("is out of quota".to_owned()),
            Error::Unauthorized(_) => Some(format!("is not signed in on machine '{machine}'")),
            _ => None,
        };
        let line = if let Some(problem) = account {
            // Another member's account may do.
            progress.spent.push(member.agent.id.clone());
            if self.pools.available(&from.pool, &progress.spent).await?.is_none() {
                return Err(error);
            }
            format!("'{name}' {problem}; moving to another member of the pool")
        } else if self.runner.is_connected(&member.runner.id) {
            return Err(error);
        } else {
            format!(
                "machine '{machine}' went offline; moving to the next member of the pool (or waiting for one to come \
                 online)"
            )
        };
        progress.lost = progress.member.take();
        self.desk
            .update(job, |record| {
                record.pool = progress.clone();
                record.status = TaskStatus::Working;
            })
            .await?;
        job.notes.add(line).await;
        job.notes.flush().await;
        Ok(())
    }

    /// As [`AgentRuntime::launch`] when `whole`, else as [`AgentRuntime::look`].
    async fn run(&self, task: AgentTask, whole: bool, cancel: CancellationToken) -> Result<Option<Launched>> {
        loop {
            // Anew each time: the runner runtime adds to the notes as well.
            let job = self.desk.assignment(task.clone())?;
            if !self.runner.is_serving() {
                return Ok(Some(Launched::Again { after: LOOK_FOR_MACHINE }));
            }
            let found = self.member(&job).await;
            job.notes.flush().await;
            let given = match found? {
                Found::Member(given) => given,
                Found::Later(after) => return Ok(Some(Launched::Again { after })),
            };
            let (id, acp_agent) = (&given.member.runner.id, given.member.acp_agent.clone());
            let placed = RunnerRuntime::placed(task.clone(), id, acp_agent, self.grace(&task));
            let result = if whole {
                self.runner.launch(placed, cancel.clone()).await.map(Some)
            } else {
                self.runner.look(placed, cancel.clone()).await
            };
            match result {
                Err(error) => self.move_on(&self.desk.assignment(task.clone())?, &given, error).await?,
                done => return done,
            }
        }
    }
}

/// See [`PoolRuntime::member`].
enum Found {
    Member(Box<pools::Assignment>),
    /// Look again after this long.
    Later(Duration),
}

#[async_trait]
impl AgentRuntime for PoolRuntime {
    fn kind(&self) -> RuntimeKind {
        RuntimeKind::Pool
    }

    async fn launch(&self, task: AgentTask, cancel: CancellationToken) -> Result<Launched> {
        tokio::select! {
            biased;
            () = cancel.cancelled() => Err(Error::Upstream("the run was stopped".into())),
            result = self.run(task, true, cancel.clone()) => {
                result?.ok_or_else(|| Error::internal("a pool task did not advance"))
            }
        }
    }

    async fn look(&self, task: AgentTask, cancel: CancellationToken) -> Result<Option<Launched>> {
        self.run(task, false, cancel).await
    }

    async fn is_alive(&self, _: &str) -> bool {
        false
    }

    /// The runner runtime stops the agents of pool steps with its own.
    async fn cleanup(&self, _: &str) -> Result<()> {
        Ok(())
    }
}
