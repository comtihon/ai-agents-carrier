//! Looks after the attempts that run, beyond the execution of the step that
//! started them: while a person thinks about a decision, the others work on.
//!
//! An attempt is its job run in the store. Whoever holds that run's lease lets
//! the agent work and writes the outcome onto it; everybody else only watches.
//! So an attempt can be taken up again anywhere, at any point.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use carrier_agents::tokens::Tokens;
use carrier_core::live::{PENDING_ANSWER, PENDING_QUESTION, QUOTA_CHECKPOINT};
use carrier_core::model::{Run, RunKind, RunStatus, StepStatus};
use carrier_core::ports::RunStore;
use carrier_core::{json, Error, Object, Result, Value};
use chrono::{DateTime, Utc};
use tokio::task::AbortHandle;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::dag::Letter;
use crate::job::{JobAgent, JobTask};
use crate::ledger::{live, Ledger};
use crate::outcome::{JobEvent, JobOutcome, News, OutcomeStatus};
use crate::record::{AttemptReason, AttemptStatus, Job};
use crate::text::clip;

/// State key of a job run with its [`JobOutcome`].
const OUTCOME: &str = "_job_outcome";

/// How often things are looked at.
#[derive(Debug, Clone, Copy)]
pub struct Pace {
    /// Between two looks at a job run, for questions and for a stop.
    pub look: Duration,
    /// How long an attempt stays reserved for a process that is gone.
    pub lease: Duration,
    /// Between two looks of a step at its plan while jobs run. Each look
    /// commits the run, so do not make it too short.
    pub step: Duration,
    /// Before the meta-agent is asked again after it gave no usable answer;
    /// longer after every further one.
    pub retry: Duration,
}

impl Default for Pace {
    fn default() -> Self {
        Self {
            look: Duration::from_secs(2),
            lease: Duration::from_secs(60),
            step: Duration::from_secs(3),
            retry: Duration::from_secs(30),
        }
    }
}

/// What the step left behind when it went to sleep.
#[derive(Clone, Copy)]
pub(crate) struct Kept {
    /// Which hold of the run it belongs to. Under a later one, another process
    /// may have changed the plan.
    pub epoch: u64,
    /// When a job may start that cannot now.
    pub wake_at: Option<DateTime<Utc>>,
}

/// The attempts of one step that this process looks after.
pub(crate) struct Room {
    events: Mutex<Vec<JobEvent>>,
    kept: Mutex<Option<Kept>>,
    /// By job run.
    watchers: Mutex<HashMap<String, AbortHandle>>,
    /// When its step last came for it.
    visited: Mutex<Instant>,
}

impl Default for Room {
    fn default() -> Self {
        let (events, kept, watchers) = Default::default();
        Self { events, kept, watchers, visited: Mutex::new(Instant::now()) }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Room {
    fn push(&self, event: JobEvent) {
        lock(&self.events).push(event);
    }

    pub fn take(&self) -> Vec<JobEvent> {
        std::mem::take(&mut lock(&self.events))
    }

    /// What was kept under `epoch`.
    pub fn kept(&self, epoch: u64) -> Option<Kept> {
        lock(&self.kept).filter(|kept| kept.epoch == epoch)
    }

    pub fn keep(&self, kept: Kept) {
        *lock(&self.kept) = Some(kept);
    }

    /// Whether the step has nothing to do yet.
    pub fn is_quiet(&self, now: DateTime<Utc>) -> bool {
        let due = lock(&self.kept).as_ref().and_then(|kept| kept.wake_at).is_some_and(|at| at <= now);
        !due && lock(&self.events).is_empty()
    }

    fn is_idle(&self) -> bool {
        lock(&self.watchers).values().all(AbortHandle::is_finished)
    }

    /// Whether its step has not come for it for `long`.
    fn is_deserted(&self, long: Duration) -> bool {
        lock(&self.visited).elapsed() >= long
    }

    fn drop_watcher(&self, run_id: &str) {
        if let Some(watcher) = lock(&self.watchers).remove(run_id) {
            watcher.abort();
        }
    }

    /// Look after nothing any more; the job runs that were. They stay as they
    /// are.
    fn leave(&self) -> Vec<String> {
        let watchers = std::mem::take(&mut *lock(&self.watchers));
        watchers.values().for_each(AbortHandle::abort);
        watchers.into_keys().collect()
    }
}

type StepKey = (String, String);

pub(crate) struct Crew {
    pub runs: Arc<dyn RunStore>,
    pub ledger: Ledger,
    pub agent: Arc<dyn JobAgent>,
    /// This process, as the holder of leases.
    pub instance: String,
    pub pace: Pace,
    rooms: Mutex<HashMap<StepKey, Arc<Room>>>,
}

impl Crew {
    pub fn new(
        runs: Arc<dyn RunStore>,
        ledger: Ledger,
        agent: Arc<dyn JobAgent>,
        instance: String,
        pace: Pace,
    ) -> Self {
        Self { runs, ledger, agent, instance, pace, rooms: Mutex::default() }
    }

    /// The room of a step this process looks after already.
    pub fn find(&self, run_id: &str, step_id: &str) -> Option<Arc<Room>> {
        let room = lock(&self.rooms).get(&(run_id.to_owned(), step_id.to_owned())).cloned()?;
        *lock(&room.visited) = Instant::now();
        Some(room)
    }

    pub fn open(&self, run_id: &str, step_id: &str) -> Arc<Room> {
        let room = Arc::<Room>::default();
        let mut rooms = lock(&self.rooms);
        // Steps that another process continued never come back for theirs.
        // What such a room knows is in the store, too. A step that is still
        // here comes every `pace.step`: one whose jobs have just ended must
        // find what they said, or steps that open rooms in turn keep emptying
        // each other's and none goes on.
        let long = self.pace.lease.max(self.pace.step * 2);
        rooms.retain(|_, room| !(room.is_idle() && room.is_deserted(long)));
        if let Some(before) = rooms.insert((run_id.to_owned(), step_id.to_owned()), Arc::clone(&room)) {
            before.leave();
        }
        room
    }

    /// Look after nothing any more, and let other processes take over at once.
    pub async fn shut_down(&self) {
        let rooms: Vec<Arc<Room>> = lock(&self.rooms).drain().map(|(_, room)| room).collect();
        let attempts: Vec<String> = rooms.iter().flat_map(|room| room.leave()).collect();
        for run_id in attempts {
            if let Err(error) = self.hand_over(&run_id).await {
                tracing::warn!(run = run_id, %error, "a job stays reserved until its lease ends");
            }
        }
    }

    async fn hand_over(&self, run_id: &str) -> Result<()> {
        let run = self.runs.get(run_id).await?;
        let Some(run) = run.filter(|run| run.owner_id.as_deref() == Some(&self.instance)) else { return Ok(()) };
        self.runs.release(run_id, &self.instance, run.epoch, true).await.map(drop)
    }

    pub fn leave(&self, run_id: &str, step_id: &str) {
        if let Some(room) = lock(&self.rooms).remove(&(run_id.to_owned(), step_id.to_owned())) {
            room.leave();
        }
    }

    pub fn leave_run(&self, run_id: &str) {
        lock(&self.rooms).retain(|(run, _), room| {
            if run == run_id {
                room.leave();
            }
            run != run_id
        });
    }

    /// Start the attempt, or take it up if it is under way. Does nothing while
    /// this process looks after it already.
    pub fn watch(self: &Arc<Self>, room: &Arc<Room>, task: JobTask) {
        let mut watchers = lock(&room.watchers);
        if watchers.get(&task.run_id).is_some_and(|watcher| !watcher.is_finished()) {
            return;
        }
        let run_id = task.run_id.clone();
        let (crew, room) = (Arc::clone(self), Arc::clone(room));
        let watcher = tokio::spawn(async move {
            let (job_id, attempt) = (task.job_id.clone(), task.attempt);
            let news = crew.attend(&room, task).await;
            room.push(JobEvent { job_id, attempt, news });
        });
        watchers.insert(run_id, watcher.abort_handle());
    }

    /// The plan has no use for this attempt any more.
    pub async fn stop(&self, room: &Room, run_id: &str) -> Result<()> {
        room.drop_watcher(run_id);
        let reason = "Stopped by the dynamic step: the plan has changed";
        self.end(run_id, reason).await
    }

    /// End an attempt whoever looks after it.
    pub async fn end(&self, run_id: &str, reason: &str) -> Result<()> {
        let ended = self.runs.finish(run_id, RunStatus::Cancelled, Some(reason)).await?;
        self.agent.stop(run_id).await;
        if let Some(run) = ended {
            self.agent.ended(&run).await;
        }
        Ok(())
    }

    pub async fn deliver(&self, letter: &Letter) -> Result<()> {
        match letter {
            Letter::Message { child_run_id, text, urgent } => self.agent.tell(child_run_id, text, *urgent),
            Letter::Answer { child_run_id, text } => {
                // The question first: the agent may ask the next one as soon
                // as it has the answer.
                self.runs.unset_state(child_run_id, &[PENDING_QUESTION.to_owned()]).await?;
                let answer = Object::from_iter([(format!("state.{PENDING_ANSWER}"), text.clone().into())]);
                self.runs.patch(child_run_id, answer).await?;
            }
        }
        Ok(())
    }

    /// What the attempt `n` of `job` goes on from: the session of the last
    /// attempt, if that stopped to ask or for want of quota.
    pub async fn checkpoint(&self, job: &Job, n: u32) -> Result<Option<Value>> {
        let mut following = job.attempt(n).map(|a| a.reason);
        for earlier in job.attempts.iter().rev().filter(|a| a.n < n) {
            // One lost in a restart worked in the session it was given itself.
            if earlier.status == AttemptStatus::Cancelled && following == Some(AttemptReason::Restart) {
                following = Some(earlier.reason);
                continue;
            }
            let Some(run_id) = &earlier.child_run_id else { return Ok(None) };
            if earlier.usage_limit.is_none() && earlier.status != AttemptStatus::NeedsInput {
                return Ok(None);
            }
            let Some(run) = self.runs.get(run_id).await? else { return Ok(None) };
            if earlier.usage_limit.is_some() {
                return Ok(run.state.get(&format!("{QUOTA_CHECKPOINT}{}", job.id)).cloned());
            }
            return Ok(stored_outcome(&run).and_then(|outcome| outcome.checkpoint));
        }
        Ok(None)
    }

    // ── one attempt ─────────────────────────────────────────────────────

    async fn attend(&self, room: &Room, task: JobTask) -> News {
        let mut asked = None;
        loop {
            match self.attend_once(room, &task, &mut asked).await {
                Ok(Some(news)) => return news,
                Ok(None) => {}
                Err(error) => {
                    tracing::warn!(run = task.run_id, job = task.job_id, %error, "looking after a job failed; trying again");
                }
            }
            tokio::time::sleep(self.pace.look).await;
        }
    }

    /// `None`: another process has it; look again.
    async fn attend_once(&self, room: &Room, task: &JobTask, asked: &mut Option<Value>) -> Result<Option<News>> {
        let mut task = task.clone();
        match self.runs.get(&task.run_id).await? {
            None => self.create(&task).await?,
            Some(run) => {
                if let Some(news) = self.settled(&task, &run).await? {
                    return Ok(Some(news));
                }
                task.recovered = true;
                // As it was given to the agent the first time.
                if let Some(Value::Object(input)) = run.step_inputs.get(&task.job_id) {
                    task.input.clone_from(input);
                }
            }
        }
        let Some(run) = self.runs.claim(&task.run_id, &self.instance, self.pace.lease, false).await? else {
            // Another process lets the agent work; its questions are for this
            // step all the same.
            if let Some(run) = self.runs.get(&task.run_id).await? {
                report_question(room, &task, &run, asked);
            }
            return Ok(None);
        };
        self.supervise(room, &task, run.epoch, asked).await
    }

    async fn create(&self, task: &JobTask) -> Result<()> {
        let text = |key: &str| task.input.get(key).and_then(Value::as_str).unwrap_or_default();
        let title = task.input.get("job").and_then(|job| job["title"].as_str()).filter(|t| !t.is_empty());
        let title = title.unwrap_or_else(|| clip(text("task"), 200));
        let request = format!("[{} #{}] {title}", task.job_id, task.attempt);
        let mut run = Run::new(&task.run_id, &task.workflow.id, request);
        run.kind = RunKind::Job;
        run.parent_run_id = Some(task.parent_run_id.clone());
        run.current_step = Some(task.job_id.clone());
        run.step_statuses.insert(task.job_id.clone(), StepStatus::Running);
        run.step_inputs.insert(task.job_id.clone(), task.input.clone().into());
        run.state.insert("request".into(), text("task").into());
        match self.runs.create(&run).await {
            // Another process was faster.
            Err(Error::Conflict(_)) => Ok(()),
            created => created,
        }
    }

    /// How the attempt ended, if it has.
    async fn settled(&self, task: &JobTask, run: &Run) -> Result<Option<News>> {
        if let Some(outcome) = stored_outcome(run) {
            if run.status == RunStatus::Running {
                self.close(task, &outcome, &run.state).await?;
            }
            return Ok(Some(News::Ended(Box::new(outcome))));
        }
        let output = || run.step_outputs.get(&task.job_id).and_then(Value::as_object).cloned();
        let outcome = match run.status {
            RunStatus::Completed => JobOutcome::finished(output().unwrap_or_default()),
            RunStatus::Failed => {
                let error = run.state.get("error").map(carrier_expr::python_str);
                let error = error.unwrap_or_else(|| "the job run failed without saying why".into());
                JobOutcome { output: output(), ..JobOutcome::failed(error) }
            }
            RunStatus::Running => return Ok(None),
            _ => return Ok(Some(News::Lost)),
        };
        Ok(Some(News::Ended(Box::new(outcome))))
    }

    async fn supervise(
        &self,
        room: &Room,
        task: &JobTask,
        epoch: u64,
        asked: &mut Option<Value>,
    ) -> Result<Option<News>> {
        self.ledger.started(&task.account, &task.run_id, &task.job_id).await?;
        let mut used = Tokens::default();
        let cancel = CancellationToken::new();
        // Dropping it leaves the agent running, for whoever is next.
        let work = self.agent.work(task, &cancel);
        tokio::pin!(work);
        let mut looks = tokio::time::interval_at(Instant::now() + self.pace.look, self.pace.look);
        looks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut renewed = Instant::now();
        let outcome = loop {
            tokio::select! {
                outcome = &mut work => break outcome,
                _ = looks.tick() => {}
            }
            match self.runs.get(&task.run_id).await {
                Ok(Some(run)) if run.status == RunStatus::Running => {
                    report_question(room, task, &run, asked);
                    if let Err(error) = self.count(room, task, &run, &mut used).await {
                        tracing::warn!(run = task.run_id, %error, "could not count the tokens of a working agent");
                    }
                }
                // Somebody ended the job run: what its agent says now is not
                // the attempt's result any more.
                Ok(_) => {
                    self.agent.stop(&task.run_id).await;
                    return Ok(Some(News::Lost));
                }
                Err(error) => tracing::warn!(run = task.run_id, %error, "could not look at a job run"),
            }
            if renewed.elapsed() >= self.pace.lease / 3 {
                match self.runs.renew(&task.run_id, &self.instance, epoch, self.pace.lease).await {
                    Ok(true) => renewed = Instant::now(),
                    Ok(false) => return Ok(None),
                    Err(error) => tracing::warn!(run = task.run_id, %error, "could not renew the lease of a job run"),
                }
            }
        };
        let Some(mut outcome) = outcome else { return Ok(Some(News::Lost)) };
        if outcome.status == OutcomeStatus::Finished {
            outcome.unread = self.agent.unread(&task.run_id);
        }
        let run = match self.runs.get(&task.run_id).await? {
            Some(run) if run.status == RunStatus::Running && run.epoch == epoch => run,
            Some(run) if run.status == RunStatus::Running => return Ok(None),
            _ => return Ok(Some(News::Lost)),
        };
        self.close(task, &outcome, &run.state).await?;
        Ok(Some(News::Ended(Box::new(outcome))))
    }

    /// Count what the working agent used since the last look.
    async fn count(&self, room: &Room, task: &JobTask, run: &Run, before: &mut Tokens) -> Result<()> {
        let Some(now) = live(&task.job_id, &run.state).filter(|now| now.total() > before.total()) else {
            return Ok(());
        };
        self.ledger.working(&task.account, &task.run_id, &task.job_id, now).await?;
        *before = now;
        room.push(JobEvent { job_id: task.job_id.clone(), attempt: task.attempt, news: News::Used });
        Ok(())
    }

    /// Write what was used, the outcome, then end the job run. In that order:
    /// who sees the outcome finds its tokens counted; an outcome without an
    /// end is found by the next look, an end without one is lost.
    async fn close(&self, task: &JobTask, outcome: &JobOutcome, state: &Object) -> Result<()> {
        let job = &task.job_id;
        self.ledger.ended(&task.account, &task.run_id, job, outcome, state).await?;
        let step = match outcome.status {
            OutcomeStatus::Finished => StepStatus::Finished,
            OutcomeStatus::Failed => StepStatus::Failed,
            OutcomeStatus::NeedsInput => StepStatus::WaitingClarification,
        };
        let mut fields = Object::from_iter([
            (format!("state.{OUTCOME}"), json!(outcome)),
            ("step_statuses".to_owned(), json!({ job.as_str(): step })),
            ("step_outputs".to_owned(), json!({ job.as_str(): outcome.output.clone().unwrap_or_default() })),
        ]);
        let status = match outcome.status {
            OutcomeStatus::Finished => RunStatus::Completed,
            OutcomeStatus::Failed => RunStatus::Failed,
            OutcomeStatus::NeedsInput => RunStatus::WaitingApproval,
        };
        if status == RunStatus::WaitingApproval {
            fields.insert("status".into(), json!(status));
        }
        self.runs.patch(&task.run_id, fields).await?;
        self.agent.stop(&task.run_id).await;
        if status != RunStatus::WaitingApproval {
            // An agent that asks goes on in its files, so those stay.
            if let Some(run) = self.runs.finish(&task.run_id, status, outcome.error.as_deref()).await? {
                self.agent.ended(&run).await;
            }
        }
        Ok(())
    }
}

fn stored_outcome(run: &Run) -> Option<JobOutcome> {
    serde_json::from_value(run.state.get(OUTCOME)?.clone()).ok()
}

/// Pass on what the working agent asks, once per question. `before`: the one
/// passed on last, while it waits.
fn report_question(room: &Room, task: &JobTask, run: &Run, before: &mut Option<Value>) {
    let asked = run.state.get(PENDING_QUESTION).filter(|q| carrier_expr::truthy(q)).cloned();
    if let Some(question) = asked.as_ref().filter(|_| *before != asked) {
        let text = carrier_expr::python_str(question.get("question").unwrap_or(question));
        room.push(JobEvent { job_id: task.job_id.clone(), attempt: task.attempt, news: News::Asked(text) });
    }
    *before = asked;
}
