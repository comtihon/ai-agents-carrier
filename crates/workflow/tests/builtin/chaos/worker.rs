//! The step the random workflows are made of, and what it did.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use carrier_core::ports::KeyValueStore;
use carrier_core::step::{BuildContext, Step, StepType, StepTypeInfo, Traits};
use carrier_core::{json, Object, Result, Value};
use carrier_graph::{Node, NodeContext, NodeError, NodeOutcome};
use carrier_steps::{EffectKey, Effects};
use serde::Deserialize;

use super::faults::Life;

/// One effect on the outside world.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Effect {
    pub run: String,
    pub step: String,
    pub iteration: u64,
    /// Whether the process learnt that the effect is recorded. One that did not
    /// may repeat it.
    pub recorded: bool,
}

/// What outlives the processes, besides their storage.
#[derive(Default)]
pub struct Ledger {
    pub effects: Mutex<Vec<Effect>>,
    /// Steps that fail until somebody repairs them.
    pub broken: Mutex<BTreeSet<String>>,
    pub violations: Mutex<Vec<String>>,
}

impl Ledger {
    pub fn violation(&self, what: String) {
        self.violations.lock().unwrap().push(what);
    }
}

pub struct Worker {
    pub ledger: Arc<Ledger>,
    pub life: Life,
    pub values: Arc<dyn KeyValueStore>,
}

#[derive(Clone, Deserialize)]
#[serde(default)]
#[derive(Default)]
struct Config {
    iteration: Option<String>,
    after: Option<String>,
    transient: u32,
    looks: u64,
    large: bool,
    breaks: bool,
    fails_softly: bool,
    counts: Option<String>,
}

impl StepType for Worker {
    fn info(&self) -> StepTypeInfo {
        StepTypeInfo { name: "worker", label: "Worker", integration: None, trigger: false }
    }

    fn traits(&self) -> Traits {
        Traits { on_finish: true, reads_all_state: true, ..Traits::default() }
    }

    fn build(&self, step: &Step, _: &BuildContext<'_>) -> Result<Arc<dyn Node>> {
        Ok(Arc::new(WorkerNode {
            id: step.id.clone(),
            config: step.parse()?,
            ledger: Arc::clone(&self.ledger),
            life: self.life.clone(),
            effects: Effects::new(Arc::clone(&self.values)),
        }))
    }
}

struct WorkerNode {
    id: String,
    config: Config,
    ledger: Arc<Ledger>,
    life: Life,
    effects: Effects,
}

impl WorkerNode {
    /// Do the one thing this visit must do once.
    async fn act(&self, ctx: &NodeContext, iteration: u64) -> Result<(), NodeError> {
        let effect = Effect { run: ctx.run_id.clone(), step: self.id.clone(), iteration, recorded: false };
        let mut at = None;
        let act = async {
            self.life.check().await;
            let mut effects = self.ledger.effects.lock().unwrap();
            at = Some(effects.len());
            effects.push(effect);
            Ok(json!(iteration))
        };
        let result = self.effects.once(&EffectKey::of(ctx, "act"), act).await?;
        self.life.check().await;
        if let Some(at) = at {
            self.ledger.effects.lock().unwrap()[at].recorded = true;
        }
        if result != json!(iteration) {
            let (run, id) = (&ctx.run_id, &self.id);
            self.ledger.violation(format!("{run}: '{id}' took the effect of {result} for that of {iteration}"));
        }
        Ok(())
    }
}

#[async_trait]
impl Node for WorkerNode {
    async fn run(&self, ctx: NodeContext) -> Result<NodeOutcome, NodeError> {
        self.life.check().await;
        let number = |key: &Option<String>| key.as_ref().and_then(|key| ctx.state.get(key)?.as_u64()).unwrap_or(0);
        // The step that counts the rounds knows its own by the count so far.
        let iteration = number(if self.config.counts.is_some() { &self.config.counts } else { &self.config.iteration });
        if let Some(before) = self.config.after.as_ref().filter(|before| !ctx.state.contains_key(*before)) {
            self.ledger.violation(format!("{}: '{}' ran without the output of '{before}'", ctx.run_id, self.id));
        }
        if ctx.attempt <= self.config.transient {
            return Err(NodeError::Transient("try again".into()));
        }
        let looks = ctx.scratch.as_ref().and_then(Value::as_u64).unwrap_or_default() + 1;
        if looks < self.config.looks {
            return Ok(NodeOutcome::again(Duration::from_millis(2), json!(looks)));
        }
        self.act(&ctx, iteration).await?;
        if self.config.breaks && self.ledger.broken.lock().unwrap().contains(&self.id) {
            return Err(NodeError::Fatal(format!("'{}' is broken", self.id)));
        }
        let output = if self.config.large { json!("x".repeat(1000)) } else { json!(iteration) };
        let mut update = Object::from_iter([(self.id.clone(), output)]);
        if let Some(counter) = &self.config.counts {
            update.insert(counter.clone(), json!(number(&self.config.counts) + 1));
        }
        self.life.check().await;
        if self.config.fails_softly {
            return Ok(NodeOutcome::SoftFailed { update, error: "never mind".into() });
        }
        Ok(NodeOutcome::Done(update))
    }
}
