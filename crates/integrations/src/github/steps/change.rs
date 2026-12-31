//! `check_change` and `commit_change`.

use carrier_core::interrupt::APPROVAL_HISTORY;
use carrier_core::{json, Error, Result, Value};
use carrier_expr::render_value;
use carrier_graph::NodeContext;

use super::{Done, GitHubNode, Operation, Waiting};
use crate::github::api::{Installation, Repo};
use crate::github::limits::Place;
use crate::github::sync;

impl GitHubNode {
    /// Check or commit a proposed change.
    pub(super) async fn change(
        &self,
        ctx: &NodeContext,
        client: &Installation,
        repo: &Repo,
        waiting: Waiting,
    ) -> Result<Done> {
        let state = &ctx.state;
        let every = self.every(state)?;
        let Some(policy) = &self.options.policy else { return Err(Error::internal("a change without a policy")) };
        let change = render_value(&self.config.change, state);
        let (github, app, number) = (&*self.github, self.as_app(Place::Head(waiting.number)), waiting.number);
        let history = state.get(APPROVAL_HISTORY).unwrap_or(&Value::Null);
        let approval = self.config.approved_by.as_deref().and_then(|step| sync::Approval::of(history, step));
        let task =
            sync::Task { github, client, app, repo, number, change: &change, policy, approval: approval.as_ref() };
        let answer = match self.config.operation {
            Operation::CommitChange => task.commit(&render_value(&self.config.checked, state)).await,
            _ => task.check().await,
        };
        match answer {
            Ok(sync::Answer::Done(mut result)) => {
                if self.config.operation == Operation::CheckChange {
                    // How often the proposer may still try, for routes.
                    result["rounds_left"] = json!(self.max_loops.map(|max| max.saturating_sub(ctx.visit)));
                }
                Ok(Done::Result(result))
            }
            Ok(sync::Answer::Over(reason)) => Ok(Done::Cancel(reason)),
            // The next try finds out how far this one came.
            Err(error) if error.error.is_transient() => waiting.later(every).ok_or(error.error),
            Err(error) => Err(error.into()),
        }
    }
}
