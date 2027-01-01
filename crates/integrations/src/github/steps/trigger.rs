//! The `github_trigger` step type.

use std::sync::Arc;

use async_trait::async_trait;
use carrier_core::step::{BuildContext, Step, StepType, StepTypeInfo, Traits};
use carrier_core::Result;
use carrier_graph::{Node, NodeContext, NodeError, NodeOutcome};
use carrier_steps::triggers::{EventTrigger, TRIGGER_PAYLOAD};
use serde::Deserialize;

use super::EVENT_KEY;
use crate::github::pull_guard::over;
use crate::github::settings::GitHub;

pub(in crate::github) const TRIGGER_TYPE: &str = "github_trigger";
const TRIGGER: EventTrigger =
    EventTrigger::payload(TRIGGER_TYPE, "GitHub Trigger", Some("github"), EVENT_KEY, |step| {
        step.parse::<TriggerConfig>().map(drop)
    });

/// `github_trigger`: publishes the event a routing rule started the run for.
///
/// The delivery may be minutes old, so the pull request is read again; if it
/// was closed or merged meanwhile the run is cancelled before any work.
pub struct GitHubTrigger {
    github: Arc<GitHub>,
}

impl GitHubTrigger {
    /// Its type, and where it puts the event unless it says otherwise.
    pub(in crate::github) const EVENTS: (&'static str, &'static str) = (TRIGGER_TYPE, EVENT_KEY);

    /// The step type.
    pub fn new(github: Arc<GitHub>) -> Self {
        Self { github }
    }
}

fn yes() -> bool {
    true
}

#[derive(Deserialize)]
struct TriggerConfig {
    #[serde(default = "yes")]
    skip_if_pr_closed: bool,
}

struct GuardedTrigger {
    github: Arc<GitHub>,
    publish: Arc<dyn Node>,
}

impl StepType for GitHubTrigger {
    fn info(&self) -> StepTypeInfo {
        TRIGGER.info()
    }

    fn traits(&self) -> Traits {
        TRIGGER.traits()
    }

    fn build(&self, step: &Step, ctx: &BuildContext<'_>) -> Result<Arc<dyn Node>> {
        let publish = TRIGGER.build(step, ctx)?;
        if !step.parse::<TriggerConfig>()?.skip_if_pr_closed {
            return Ok(publish);
        }
        Ok(Arc::new(GuardedTrigger { github: Arc::clone(&self.github), publish }))
    }
}

#[async_trait]
impl Node for GuardedTrigger {
    async fn run(&self, ctx: NodeContext) -> Result<NodeOutcome, NodeError> {
        if let Some(event) = ctx.state.get(TRIGGER_PAYLOAD) {
            if let Some(reason) = over(&self.github, event).await {
                return Err(NodeError::CancelRun(reason));
            }
        }
        self.publish.run(ctx).await
    }
}
