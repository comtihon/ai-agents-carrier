use std::sync::{Arc, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use carrier_core::model::WorkflowDefinition;
use carrier_core::ports::Repository;
use carrier_core::Result;
use carrier_integrations::pubsub::Subscriber;
use carrier_workflow::instance::{InstanceState, InstanceTakeover};
use tokio::sync::broadcast::{self, error::RecvError};
use tokio_util::sync::CancellationToken;

use crate::app::Background;

/// Between two looks at whether this process is the one that executes runs.
const LOOK: Duration = Duration::from_secs(2);

/// Keeps the subscriptions of `pubsub` triggers in step with the stored
/// workflows, in the process that executes runs: one that was replaced would
/// take messages it can start nothing for.
pub(super) struct Subscription {
    pub subscriber: Arc<Subscriber>,
    pub workflows: Arc<dyn Repository<WorkflowDefinition>>,
    pub changes: broadcast::Sender<String>,
    /// Set before anything runs; `None` inside: this process always executes.
    pub takeover: Arc<OnceLock<Option<Arc<InstanceTakeover>>>>,
}

impl Subscription {
    fn executes(&self) -> bool {
        let takeover = self.takeover.get().and_then(Option::as_ref);
        takeover.is_none_or(|takeover| takeover.state() == InstanceState::Active)
    }

    async fn follow(&self, id: &str) {
        match self.workflows.get(id).await {
            Ok(Some(workflow)) => self.subscriber.sync(&workflow).await,
            Ok(None) => self.subscriber.remove(id).await,
            Err(error) => tracing::error!(workflow = id, %error, "its Pub/Sub triggers could not be updated"),
        }
    }

    async fn begin(&self) -> bool {
        let begun: Result<()> = self.subscriber.start().await;
        if let Err(error) = &begun {
            tracing::error!(%error, "subscribing to Pub/Sub failed; trying again");
        }
        begun.is_ok()
    }

    async fn keep(&self) {
        // Before the first look at the workflows, so that no change is missed.
        let mut changes = self.changes.subscribe();
        let mut look = tokio::time::interval(LOOK);
        let mut subscribed = false;
        loop {
            tokio::select! {
                _ = look.tick() => match (self.executes(), subscribed) {
                    (true, false) => subscribed = self.begin().await,
                    (false, true) => {
                        self.subscriber.stop().await;
                        subscribed = false;
                    }
                    _ => {}
                },
                change = changes.recv() => match change {
                    Ok(id) if subscribed => self.follow(&id).await,
                    Ok(_) => {}
                    // Too many at once to know which: subscribe anew.
                    Err(RecvError::Lagged(_)) => {
                        self.subscriber.stop().await;
                        subscribed = false;
                    }
                    Err(RecvError::Closed) => return,
                },
            }
        }
    }
}

#[async_trait]
impl Background for Subscription {
    async fn run(&self, stop: CancellationToken) {
        stop.run_until_cancelled(self.keep()).await;
        self.subscriber.stop().await;
    }
}
