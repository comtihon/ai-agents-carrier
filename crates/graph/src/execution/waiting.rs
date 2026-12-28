//! Steps that have started and are not finished: suspended, asleep until a
//! time they named, or backing off after a transient error.

use std::time::Duration;

use chrono::{DateTime, Utc};
use serde_json::Value;

use super::{after, Execution};
use crate::control::Delivery;
use crate::engine::deliver;
use crate::{EngineError, Event, Interrupt, NodeError, Progress, State, Suspended, Token, TokenStatus};

impl Execution<'_> {
    pub(super) async fn suspend(
        &mut self,
        id: u64,
        node: &str,
        interrupt: Interrupt,
        update: State,
        scratch: Option<Value>,
    ) -> Result<(), EngineError> {
        self.engine.reducer.merge(&mut self.checkpoint.state, update);
        if let Some(token) = self.checkpoint.token_mut(id) {
            token.status = TokenStatus::Suspended { interrupt: interrupt.clone() };
            token.attempt = 1;
            token.resume = None;
            token.recovered = false;
            token.scratch = scratch;
        }
        self.events.push(Event::Suspended { node: node.to_owned(), interrupt });
        self.commit().await?;
        if let Some(index) = self.early.iter().position(|d| d.node == node) {
            let delivery = self.early.remove(index);
            self.accept(delivery).await?;
        }
        Ok(())
    }

    /// The step asked to run again after `delay`: hold nothing until then.
    pub(super) async fn sleep(
        &mut self,
        id: u64,
        node: &str,
        delay: Duration,
        update: State,
        scratch: Value,
    ) -> Result<(), EngineError> {
        let at = after(delay);
        self.engine.reducer.merge(&mut self.checkpoint.state, update);
        if let Some(token) = self.checkpoint.token_mut(id) {
            token.status = TokenStatus::Delayed { until: at };
            token.resume = None;
            token.recovered = false;
            token.scratch = Some(scratch);
        }
        self.events.push(Event::Sleeping { node: node.to_owned(), until: at });
        self.commit().await
    }

    pub(super) fn schedule_retry(&mut self, id: u64, node: &str, error: &NodeError) -> bool {
        let NodeError::Transient(message) = error else { return false };
        let Some(policy) = self.engine.graph.node(node).map(|s| s.retry) else { return false };
        let Some(token) = self.checkpoint.token_mut(id) else { return false };
        if token.attempt >= policy.max_attempts {
            return false;
        }
        let at = after(policy.backoff(token.attempt));
        token.attempt += 1;
        token.recovered = false;
        token.status = TokenStatus::Delayed { until: at };
        let (attempt, error) = (token.attempt, message.clone());
        self.events.push(Event::Retrying { node: node.to_owned(), attempt, at, error });
        true
    }

    pub(super) async fn accept(&mut self, delivery: Delivery) -> Result<(), EngineError> {
        let Delivery { node, value, ack } = delivery;
        if self.may_suspend(&node) && !self.checkpoint.suspended().any(|(token, _)| token.node == node) {
            self.early.push(Delivery { node, value, ack });
            return Ok(());
        }
        let delivered = deliver(&mut self.checkpoint, &node, value);
        if delivered {
            self.events.push(Event::Resumed { node });
            self.commit().await?;
        }
        // The caller may have gone; the value is committed either way.
        let _ = ack.send(delivered);
        Ok(())
    }

    /// A step at `node` has started and not finished: it may yet suspend.
    pub(super) fn may_suspend(&self, node: &str) -> bool {
        let started = |t: &Token| match t.status {
            TokenStatus::Running => true,
            // Not one that waits for its route's delay.
            TokenStatus::Delayed { .. } => t.admitted,
            _ => false,
        };
        self.checkpoint.tokens.iter().any(|t| t.node == node && started(t))
    }

    /// `node` finished without suspending: nobody will take these values.
    pub(super) fn reject_early(&mut self, node: &str) {
        if self.may_suspend(node) {
            return;
        }
        let (rejected, kept) = std::mem::take(&mut self.early).into_iter().partition::<Vec<_>, _>(|d| d.node == node);
        self.early = kept;
        for Delivery { ack, .. } in rejected {
            let _ = ack.send(false);
        }
    }

    pub(super) fn next_wake(&self) -> Option<DateTime<Utc>> {
        self.checkpoint
            .tokens
            .iter()
            .filter_map(|t| match t.status {
                TokenStatus::Delayed { until } => Some(until),
                _ => None,
            })
            .min()
    }

    pub(super) fn paused(&self) -> Progress {
        let waiting = self
            .checkpoint
            .suspended()
            .map(|(token, interrupt)| Suspended { node: token.node.clone(), interrupt: interrupt.clone() })
            .collect();
        Progress::Paused { waiting, state: self.checkpoint.state.clone() }
    }
}
