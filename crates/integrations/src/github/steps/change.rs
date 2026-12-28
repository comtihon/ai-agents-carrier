//! `check_change` and `commit_change`.

use carrier_core::{Error, Object, Result};
use carrier_expr::render_value;

use super::{Done, GitHubNode, Operation, Waiting};
use crate::github::api::{Installation, Repo};
use crate::github::sync;

impl GitHubNode {
    /// Check or commit a proposed change.
    pub(super) async fn change(
        &self,
        state: &Object,
        client: &Installation,
        repo: &Repo,
        waiting: Waiting,
    ) -> Result<Done> {
        let every = self.every(state)?;
        let Some(policy) = &self.options.policy else { return Err(Error::internal("a change without a policy")) };
        let change = render_value(&self.config.change, state);
        let (github, app, number) = (&*self.github, self.options.app.as_deref(), waiting.number);
        let task = sync::Task { github, client, app, repo, number, change: &change, policy };
        let answer = match self.config.operation {
            Operation::CommitChange => task.commit(&render_value(&self.config.checked, state)).await,
            _ => task.check().await,
        };
        match answer {
            Ok(sync::Answer::Done(result)) => Ok(Done::Result(result)),
            Ok(sync::Answer::Over(reason)) => Ok(Done::Cancel(reason)),
            // The next try finds out how far this one came.
            Err(error) if error.error.is_transient() => waiting.later(every).ok_or(error.error),
            Err(error) => Err(error.into()),
        }
    }
}
