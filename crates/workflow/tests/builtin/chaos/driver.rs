//! Plays one case: the processes, the people, and what goes wrong.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use carrier_core::concurrency::SlotTiming;
use carrier_core::interrupt::Decision;
use carrier_core::model::{Caller, Run, RunStatus, StepStatus};
use carrier_core::ports::{RunFilter, StartRun};
use carrier_core::{json, Error, Object, Value};
use carrier_store::Store;
use carrier_workflow::outputs::OutputRef;
use carrier_workflow::RunConfig;
use tokio::time::Instant;

use super::faults::{Journal, Life};
use super::plan::Plan;
use super::worker::{Effect, Ledger, Worker};
use super::Random;
use crate::database::Database;
use crate::world::{Ground, Process, World};

const LEASE: Duration = Duration::from_millis(250);
/// Longer than any case takes unless something waits for nobody.
const PATIENCE: Duration = Duration::from_secs(20);

struct Instance {
    world: World,
    life: Life,
}

struct Case {
    random: Random,
    plan: Plan,
    ground: Ground,
    ledger: Arc<Ledger>,
    journal: Arc<Journal>,
    instances: Vec<Instance>,
    started: u32,
    /// Things that may still go wrong.
    trouble: u64,
    /// Times a person made steps run again.
    repeats: u64,
    log: Vec<String>,
}

/// How a run and its effects ended.
#[derive(Debug, PartialEq)]
struct Ending {
    status: RunStatus,
    steps: BTreeMap<String, StepStatus>,
    outputs: BTreeSet<String>,
    state: Value,
}

impl Ending {
    /// Whether a run that `shown` describes went this way. A process that dies
    /// between a commit and showing it takes the details of the step with it.
    fn is_told_by(&self, shown: &Self, undisturbed: bool) -> bool {
        let same = |(step, status): (&String, &StepStatus)| {
            let told = shown.steps.get(step);
            let vague = !undisturbed && matches!(status, StepStatus::Skipped | StepStatus::Failed);
            told == Some(status) || (vague && told == Some(&StepStatus::Finished))
        };
        let outputs = if undisturbed { shown.outputs == self.outputs } else { shown.outputs.is_subset(&self.outputs) };
        self.status == shown.status && self.state == shown.state && outputs && self.steps.iter().all(same)
    }
}

pub async fn check(seed: u64, database: Database) -> Result<(), String> {
    let calm = Case::new(seed, Database::Memory(Store::memory()), 0).await.play().await;
    let (expected, calm) = calm.map_err(|error| format!("undisturbed: {error}"))?;
    let mut random = Random(seed ^ 0x5eed);
    let trouble = 1 + random.below(8);
    let mut case = Case::new(seed, database, trouble).await;
    case.random = random;
    let steps = serde_json::to_string(&case.plan.steps).unwrap();
    let journal = Arc::clone(&case.journal);
    let story = match case.play().await {
        Err(error) => error,
        Ok((ending, case)) => match case.compare(&expected, &ending, &calm).await {
            Ok(()) if std::env::var_os("CARRIER_CHAOS_SEED").is_none() => return Ok(()),
            Ok(()) => {
                eprintln!("{steps}\n{}", case.log.join("\n"));
                return Ok(());
            }
            Err(error) => format!("{error}\n{}", case.log.join("\n")),
        },
    };
    let statuses = journal.statuses.lock().unwrap();
    Err(format!("{story}\nstatuses: {statuses:?}\nsteps: {steps}"))
}

impl Case {
    async fn new(seed: u64, database: Database, trouble: u64) -> Self {
        let plan = Plan::new(&mut Random(seed));
        let ledger = Arc::new(Ledger::default());
        ledger.broken.lock().unwrap().clone_from(&plan.broken);
        Self {
            random: Random(seed),
            plan,
            ground: Ground::new(database),
            ledger,
            journal: Arc::default(),
            instances: Vec::new(),
            started: 0,
            trouble,
            repeats: 0,
            log: Vec::new(),
        }
    }

    async fn start_instance(&mut self) {
        self.started += 1;
        let name = format!("p{}", self.started);
        let life = Life::new(&name, self.random.next(), Arc::clone(&self.journal));
        let values = self.ground.database.open().await.key_values();
        let worker = Worker { ledger: Arc::clone(&self.ledger), life: life.clone(), values };
        let wire = life.clone();
        let config = RunConfig {
            lease_ttl: LEASE,
            heartbeat: Duration::from_millis(10),
            max_recoveries: 0,
            slots: SlotTiming { ttl: LEASE, poll: Duration::from_millis(3) },
            ..RunConfig::new(&*name)
        };
        let process = Process {
            types: vec![Arc::new(worker)],
            config,
            unowned_grace: Duration::from_millis(100),
            storage: Box::new(move |ports| wire.between(ports)),
        };
        let world = World::start_process(self.ground.clone(), process).await;
        self.instances.push(Instance { world, life });
    }

    fn note(&mut self, what: impl Into<String>) {
        self.log.push(what.into());
    }

    /// Any of the two processes; a dead one is replaced first.
    async fn instance(&mut self) -> usize {
        self.instances.retain(|instance| !instance.life.dead.is_cancelled());
        while self.instances.len() < 2 {
            self.start_instance().await;
        }
        usize::try_from(self.random.below(2)).unwrap()
    }

    /// The raw storage, which no process stands between.
    fn store(&self) -> &Store {
        &self.instances[0].world.store
    }

    async fn runs(&self) -> Vec<Run> {
        let filter = RunFilter { limit: 100, ..RunFilter::default() };
        let store = self.store().runs();
        let mut runs = Vec::new();
        for listed in store.list(&filter).await.unwrap().0 {
            runs.extend(store.get(&listed.id).await.unwrap());
        }
        runs
    }

    async fn play(mut self) -> Result<(Ending, Self), String> {
        self.instance().await;
        let finish = json!([{"id": "bye", "type": "worker"}]);
        let child = json!([{"id": "born", "type": "worker"}, {"id": "asked", "type": "human_approval"},
            {"id": "grown", "type": "worker"}]);
        let world = &self.instances[0].world;
        // Under limits, runs also crash and move while they queue or hold a slot.
        world.save(json!({"id": "child", "steps": child, "max_concurrency": 1})).await;
        world.save(json!({"id": "wf", "steps": self.plan.steps, "on_finish": finish, "max_concurrency": 1})).await;
        let deadline = Instant::now() + PATIENCE;
        loop {
            let at = self.instance().await;
            let runs = self.runs().await;
            let main = runs.iter().find(|run| run.graph_id == "wf");
            if Instant::now() > deadline {
                return Err(format!("stuck: {}\n{}", describe(&runs), self.log.join("\n")));
            }
            let Some(main) = main else {
                self.begin(at).await;
                continue;
            };
            self.interfere(at, main).await;
            for run in &runs {
                self.attend(run).await;
            }
            let at = self.instance().await;
            let Instance { world, life } = &self.instances[at];
            alive(life, world.runs.take_over_abandoned()).await;
            let runs = self.runs().await;
            let main = runs.iter().find(|run| run.graph_id == "wf");
            let over = runs.iter().all(|run| run.status.is_terminal() && run.status != RunStatus::Failed);
            if let Some(main) = main.filter(|_| over && self.trouble == 0) {
                self.quiet().await;
                return Ok((self.ending(&main.id).await, self));
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }

    /// Wait for what a finished run is followed by.
    async fn quiet(&self) {
        for Instance { world, life } in &self.instances {
            alive(life, world.runs.idle()).await;
        }
    }

    async fn begin(&mut self, at: usize) {
        let request = StartRun { workflow_id: "wf".into(), user_request: "go".into(), ..StartRun::default() };
        if self.trouble > 0 && self.random.below(4) == 0 {
            self.die_soon(at, 6);
        }
        let Instance { world, life } = &self.instances[at];
        if let Some(Err(error)) = alive(life, world.runs.start_as(&Caller::System, request)).await {
            panic!("could not start: {error}");
        }
    }

    fn die_soon(&mut self, at: usize, operations: u64) {
        let (after, executed) = (self.random.below(operations), self.random.below(2) == 0);
        self.trouble -= 1;
        self.instances[at].life.end_in(after, executed);
        let name = self.instances[at].life.name.clone();
        self.note(format!("{name} dies in {after} operations, executed: {executed}"));
    }

    async fn interfere(&mut self, at: usize, run: &Run) {
        if self.trouble == 0 || self.random.below(6) != 0 {
            return;
        }
        let id = run.id.as_str();
        match self.random.below(8) {
            0..=3 => self.die_soon(at, 60),
            4 => {
                let Some(owner) = run.owner_id.clone().filter(|_| run.status == RunStatus::Running) else { return };
                self.trouble -= 1;
                self.note(format!("the lease of {owner} ends"));
                self.store().runs().release(id, &owner, run.epoch, true).await.unwrap();
            }
            5 => {
                self.trouble -= 1;
                let name = self.instances[at].life.name.clone();
                self.note(format!("{name} shuts down"));
                let Instance { world, life } = &self.instances[at];
                alive(life, world.runs.shutdown(Duration::from_secs(5))).await;
                life.dead.cancel();
            }
            6 if run.status == RunStatus::Running => {
                self.trouble -= 1;
                self.repeats += 1;
                self.note("somebody terminates the run");
                let Instance { world, life } = &self.instances[at];
                expected(alive(life, world.runs.terminate(&Caller::System, id)).await);
            }
            7 if run.status != RunStatus::Running && run.status != RunStatus::Rejected => {
                let done = |step: &&String| run.step_statuses.get(*step) == Some(&StepStatus::Finished);
                let steps: Vec<String> = self.plan.top.iter().filter(done).cloned().collect();
                if steps.is_empty() {
                    return;
                }
                let step = steps[usize::try_from(self.random.below(steps.len() as u64)).unwrap()].clone();
                self.trouble -= 1;
                self.repeats += 1;
                self.note(format!("somebody restarts the {:?} run from {step}", run.status));
                let Instance { world, life } = &self.instances[at];
                expected(alive(life, world.runs.restart_from(&Caller::System, id, &step)).await);
            }
            _ => {}
        }
    }

    /// Do what a run needs a person for.
    async fn attend(&mut self, run: &Run) {
        let at = self.instance().await;
        let id = run.id.as_str();
        match run.status {
            RunStatus::WaitingApproval => {
                let step = run.current_step.clone().unwrap_or_default();
                let decision = Decision {
                    corrections: Object::from_iter([("0".to_owned(), json!("yes"))]),
                    ..Decision::default()
                };
                let rejected = self.plan.rejected.contains(&step);
                let (one, other) = (&self.instances[at], &self.instances[1 - at]);
                let decide = |instance: &Instance| {
                    let (runs, life, decision) = (instance.world.runs.clone(), instance.life.clone(), decision.clone());
                    async move {
                        let decided = async {
                            match rejected {
                                true => runs.reject(&Caller::System, id, decision).await,
                                false => runs.approve(&Caller::System, id, decision).await,
                            }
                        };
                        expected(alive(&life, decided).await);
                    }
                };
                // Impatient people click twice.
                match self.random.0 % 3 {
                    0 if self.trouble > 0 => drop(tokio::join!(decide(one), decide(other))),
                    _ => decide(one).await,
                }
            }
            RunStatus::Failed => {
                let failed: Vec<&String> =
                    run.step_statuses.iter().filter(|(_, s)| **s == StepStatus::Failed).map(|(id, _)| id).collect();
                self.ledger.broken.lock().unwrap().retain(|step| !failed.contains(&step));
                self.repeats += 1;
                self.note(format!("somebody retries the run, failed: {failed:?} {:?}", run.state.get("error")));
                let Instance { world, life } = &self.instances[at];
                expected(alive(life, world.runs.retry(&Caller::System, id)).await);
            }
            _ => {}
        }
    }

    async fn ending(&self, id: &str) -> Ending {
        let run = self.store().runs().get(id).await.unwrap().unwrap();
        Ending {
            status: run.status,
            steps: run.step_statuses.clone(),
            outputs: run.step_outputs.keys().cloned().collect(),
            state: comparable(&run.state, id),
        }
    }

    async fn compare(&self, expected: &Ending, ending: &Ending, calm: &Self) -> Result<(), String> {
        let violations = self.ledger.violations.lock().unwrap().clone();
        if let Some(violation) = violations.first() {
            return Err(violation.clone());
        }
        if !expected.is_told_by(ending, self.log.is_empty()) {
            return Err(format!("expected {expected:?}\n     got {ending:?}"));
        }
        for run in self.runs().await {
            self.check_run(&run).await?;
        }
        self.check_effects(&calm.effects(), calm.runs().await.len()).await
    }

    async fn check_run(&self, run: &Run) -> Result<(), String> {
        let checkpoint = self.store().checkpointer().load(&run.id).await.unwrap().unwrap();
        if !checkpoint.tokens.is_empty() {
            return Err(format!("{:?} run with open branches: {:?}", run.status, checkpoint.tokens));
        }
        let (shown, stored) = (comparable(&run.state, &run.id), comparable(&checkpoint.state, &run.id));
        if shown != stored {
            return Err(format!("the document shows {shown}\nthe checkpoint has {stored}"));
        }
        let commits = self.journal.commits.lock().unwrap();
        let sequence: Vec<u64> = commits[&run.id].iter().map(|(seq, _)| *seq).collect();
        // One whose process died right after it is not in the journal.
        if sequence.windows(2).any(|pair| pair[1] <= pair[0]) {
            return Err(format!("two executions committed: {:?}", commits[&run.id]));
        }
        for (_, from, to) in self.journal.statuses.lock().unwrap().iter() {
            let legal = match from {
                RunStatus::Running => *to != RunStatus::Running,
                RunStatus::Cancelled | RunStatus::Rejected => false,
                RunStatus::Failed | RunStatus::Completed => *to == RunStatus::Running,
                _ => matches!(to, RunStatus::Running | RunStatus::Failed),
            };
            if !legal {
                return Err(format!("a run went from {from:?} to {to:?}"));
            }
        }
        Ok(())
    }

    /// Effects of each step by iteration: all of them, and the recorded ones.
    fn effects(&self) -> BTreeMap<(String, u64), (u64, u64)> {
        let mut counted = BTreeMap::new();
        for Effect { step, iteration, recorded, .. } in self.ledger.effects.lock().unwrap().iter() {
            let count: &mut (u64, u64) = counted.entry((step.clone(), *iteration)).or_default();
            count.0 += 1;
            count.1 += u64::from(*recorded);
        }
        counted
    }

    async fn check_effects(&self, calm: &BTreeMap<(String, u64), (u64, u64)>, runs: usize) -> Result<(), String> {
        let effects = self.effects();
        // Two processes that both believe to hold a run may both act once.
        let stolen = self.journal.stolen.load(Ordering::SeqCst);
        let excused = self.repeats + stolen;
        for key in calm.keys() {
            let (all, recorded) = effects.get(key).copied().unwrap_or_default();
            // The steps of a child act in every child. Those of the run itself
            // once in each iteration, which is part of the key.
            let due = if key.0 == "born" || key.0 == "grown" { runs as u64 - 1 } else { 1 };
            // `on_finish` is not repeated after a crash.
            if all < due && key.0 != "bye" {
                return Err(format!("the effect of {key:?} is lost: {all} of {due}"));
            }
            // Made to run again, a step does all of it once more.
            if recorded > due * (1 + self.repeats) + stolen {
                return Err(format!("the effect of {key:?} happened {recorded} times, not {due}"));
            }
        }
        if let Some(key) = effects.keys().find(|key| !calm.contains_key(*key)) {
            return Err(format!("{key:?} should not have run"));
        }
        let started = self.runs().await.len();
        if started < runs || (excused == 0 && started != runs) {
            return Err(format!("{started} runs instead of {runs}"));
        }
        Ok(())
    }
}

/// What a call returned, unless its process died over it.
async fn alive<T>(life: &Life, call: impl Future<Output = T>) -> Option<T> {
    tokio::select! {
        biased;
        () = life.dead.cancelled() => None,
        result = call => Some(result),
    }
}

/// The run may have moved on since somebody looked at it.
fn expected<T>(result: Option<Result<T, Error>>) {
    match result {
        None | Some(Ok(_) | Err(Error::Conflict(_))) => {}
        Some(Err(error)) => panic!("unexpected: {error}"),
    }
}

fn describe(runs: &[Run]) -> String {
    let line = |run: &Run| {
        format!(
            "{} {} {:?} at {:?}, owner {:?} epoch {} until {:?}: {:?}",
            run.graph_id,
            run.id,
            run.status,
            run.current_step,
            run.owner_id,
            run.epoch,
            run.lease_expires_at,
            run.step_statuses
        )
    };
    runs.iter().map(line).collect::<Vec<_>>().join("\n")
}

/// The state without what differs between two runs of the same workflow.
fn comparable(state: &Object, id: &str) -> Value {
    fn strip(value: &mut Value) {
        if let Some(reference) = OutputRef::of(value) {
            *value = json!({"stored": reference.bytes});
        }
        match value {
            Value::Object(fields) => {
                fields.retain(|key, _| !matches!(key.as_str(), "child_run_id" | "decided_at"));
                fields.values_mut().for_each(strip);
            }
            Value::Array(items) => items.iter_mut().for_each(strip),
            _ => {}
        }
    }
    // Parallel branches are approved in any order, and a step that a person
    // made run again is approved again: which steps were is what stays.
    let approved = state.get("approval_history").and_then(Value::as_array).into_iter().flatten();
    let approved: BTreeSet<String> = approved.map(|e| format!("{} {}", e["step_id"], e["approved"])).collect();
    let shown = state.iter().filter(|(key, _)| !matches!(key.as_str(), "_on_finish" | "error" | "approval_history"));
    let mut shown = Value::Object(shown.map(|(key, value)| (key.clone(), value.clone())).collect());
    strip(&mut shown);
    shown["approved"] = json!(approved);
    // Objects are equal whatever the order of their keys.
    serde_json::from_str(&shown.to_string().replace(id, "RUN")).unwrap()
}
