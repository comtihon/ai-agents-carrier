//! `check_base` and `fix_base`.

use carrier_core::{json, Object, Result};
use carrier_graph::NodeContext;

use super::{Done, GitHubNode, Operation, Waiting};
use crate::github::api::{Installation, Repo};
use crate::github::base::{Answer, Blocked, Look, Patient};
use crate::shared::json::text;
use crate::shared::steps::render;

impl GitHubNode {
    pub(super) async fn base(
        &self,
        ctx: &NodeContext,
        client: &Installation,
        repo: &Repo,
        waiting: Waiting,
    ) -> Result<Done> {
        let config = self.github.config().await?;
        let own_slug = config.as_ref().map(|c| c.app_slug.as_str()).unwrap_or_default();
        let patient = Patient { github: &self.github, client, repo, number: waiting.number, own_slug };
        match self.config.operation {
            Operation::FixBase => self.fix_base(ctx, patient, waiting).await,
            _ => self.check_base(&ctx.state, patient, waiting).await,
        }
    }

    /// Say whether the base branch is what makes the checks red.
    async fn check_base(&self, state: &Object, patient: Patient<'_>, waiting: Waiting) -> Result<Done> {
        let every = self.every(state)?;
        let so_far = match patient.look().await {
            Ok(Look::Over(reason)) => return Ok(Done::Cancel(reason)),
            Ok(Look::Done(health)) => return Ok(Done::Result(json!(health))),
            Ok(Look::Wait(health)) => Ok(health),
            Err(error) if error.error.is_transient() => Err(error.error),
            Err(error) => return Err(error.into()),
        };
        match waiting.later(every) {
            Some(later) => Ok(later),
            None => Ok(Done::Result(json!(so_far?))),
        }
    }

    /// Let the pull request wait for a repair of its base branch.
    async fn fix_base(&self, ctx: &NodeContext, patient: Patient<'_>, waiting: Waiting) -> Result<Done> {
        let every = self.every(&ctx.state)?;
        let blocked = Blocked {
            patient,
            installation: &waiting.subject.installation,
            run_id: &ctx.run_id,
            rule: ctx.state.get("trigger_info").map(|info| text(&info["rule"])).unwrap_or_default(),
            diagnosis: render(self.config.diagnosis.as_ref(), &ctx.state),
        };
        let failed = match blocked.fix().await {
            Ok(Answer::Over(reason)) => return Ok(Done::Cancel(reason)),
            Ok(Answer::Done(result)) => return Ok(Done::Result(result)),
            Ok(Answer::Busy) => None,
            Err(error) if error.error.is_transient() => Some(error.error),
            Err(error) => return Err(error.into()),
        };
        waiting.later(every).ok_or_else(|| {
            let busy = "another run still opens the repair of the base branch";
            failed.unwrap_or_else(|| carrier_core::Error::Conflict(busy.into()))
        })
    }
}
