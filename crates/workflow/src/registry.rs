//! Every step type the process knows, by name.

use std::collections::BTreeMap;
use std::sync::Arc;

use carrier_core::step::{Step, StepType, StepTypeInfo};
use carrier_core::{Error, Result};

use crate::control;

/// Types that existed once, with what to write instead.
const REMOVED: [(&str, &str); 1] = [(
    "llm_structured",
    "Replace it with 'langgraph-agent' or 'claude-agent'; the structured `output` spec becomes the agent step's \
     `output_mapping`.",
)];

/// The step types workflows may use. Built once at start-up; `parallel`,
/// `join`, `proceed_or` and `switch` are always in it.
#[derive(Default)]
pub struct StepRegistry {
    /// Under their own name and every alias.
    types: BTreeMap<&'static str, Arc<dyn StepType>>,
}

impl StepRegistry {
    pub fn new() -> Self {
        let types = control::step_types().map(|t| (t.info().name, t)).collect();
        Self { types }
    }

    /// Fails when a name or alias is taken: two implementations of one type
    /// are a wiring mistake.
    pub fn register(&mut self, step_type: Arc<dyn StepType>) -> Result<()> {
        let names = std::iter::once(step_type.info().name).chain(step_type.aliases().iter().copied());
        for name in names {
            if self.types.insert(name, Arc::clone(&step_type)).is_some() {
                return Err(Error::Internal(format!("step type '{name}' is registered twice")));
            }
        }
        Ok(())
    }

    pub fn get(&self, kind: &str) -> Option<&Arc<dyn StepType>> {
        self.types.get(kind)
    }

    /// The type of `step`, or an error that says what is wrong with it.
    pub fn resolve(&self, workflow_id: &str, step: &Step) -> Result<&Arc<dyn StepType>> {
        if let Some(found) = self.get(&step.kind) {
            return Ok(found);
        }
        Err(Error::Invalid(match REMOVED.iter().find(|(name, _)| *name == step.kind) {
            Some((name, advice)) => {
                format!("Step '{}' in graph '{workflow_id}' uses the removed step type '{name}'. {advice}", step.id)
            }
            None => format!("Unknown step type '{}' in graph '{workflow_id}'", step.kind),
        }))
    }

    /// Every type once, aliases as entries of their own: authors pick by name.
    pub fn catalogue(&self) -> Vec<StepTypeInfo> {
        let entry = |(name, step_type): (&&'static str, &Arc<dyn StepType>)| StepTypeInfo { name, ..step_type.info() };
        self.types.iter().map(entry).collect()
    }

    /// The integration whose own step types `steps` use, if any. A workflow
    /// using them is managed by whoever manages that integration.
    pub(crate) fn uses_any_of(&self, steps: &[Step], names: &[&str]) -> bool {
        steps.iter().any(|s| self.get(&s.kind).is_some_and(|t| names.contains(&t.info().name)))
    }
}
