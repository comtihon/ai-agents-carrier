//! `check_base`, `retry_checks` and `fix_base`.

use carrier_core::interrupt::APPROVAL_HISTORY;
use carrier_core::model::WorkflowDefinition;
use carrier_core::step::Step;
use carrier_core::{json, Error, Object, Result};
use carrier_graph::NodeContext;

use super::{Done, GitHubNode, Operation, Subject, Waiting};
use crate::github::api::{Installation, Repo};
use crate::github::base::{Answer, Blocked, Look, Patient};
use crate::shared::json::{items, text};
use crate::shared::steps::render;

/// How conditions and templates read `base_fix` of the event.
const READS: [&str; 3] = [".base_fix", "'base_fix'", "\\\"base_fix\\\""];

/// Refuse a workflow that calls `fix_base` and does not know the run that comes
/// of it: an agent would take the repair for any other pull request.
pub(super) fn check_workflow(step: &Step, workflow: &WorkflowDefinition) -> Result<()> {
    for other in &workflow.steps {
        let text = serde_json::to_string(other).map_err(|e| Error::internal(e.to_string()))?;
        if READS.iter().any(|read| text.contains(read)) {
            return Ok(());
        }
    }
    Err(Error::Invalid(format!(
        "step '{}': fix_base starts this workflow again, for the pull request that repairs the base branch, and no step \
         looks at github_event.base_fix. Add a route for that run, such as \"github_event.get('base_fix')\" to the \
         coder, and {{github_event.brief}} to what the coder is asked (docs/github.md, \"The repair in a workflow of \
         your own\")",
        step.id
    )))
}

/// The routing rule that started the run; empty when somebody did by hand.
fn rule_of(state: &Object) -> String {
    state.get("trigger_info").map(|info| text(&info["rule"])).unwrap_or_default()
}

/// How many requests of the run a person agreed to.
fn approvals(state: &Object) -> usize {
    let history = state.get(APPROVAL_HISTORY).map(items).unwrap_or_default();
    history.iter().filter(|entry| entry["approved"] == json!(true)).count()
}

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
        let patient = Patient {
            github: &self.github,
            client,
            repo,
            number: waiting.number,
            own_slug,
            run_id: &ctx.run_id,
            approvals: approvals(&ctx.state),
        };
        match self.config.operation {
            Operation::FixBase => self.fix_base(ctx, patient, waiting).await,
            _ => self.look_at_checks(&ctx.state, patient, waiting).await,
        }
    }

    /// Say whether the base branch is what makes the checks red, or run those
    /// again that failed before a step of the project ran.
    async fn look_at_checks(&self, state: &Object, patient: Patient<'_>, waiting: Waiting) -> Result<Done> {
        let every = self.every(state)?;
        let looked = match self.config.operation {
            Operation::RetryChecks => patient.retry_early(&waiting.subject.installation, &rule_of(state)).await,
            _ => patient.look().await,
        };
        let so_far = match looked {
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

    /// Open the repair of the branch the event is about, which is about no pull
    /// request.
    pub(super) async fn fix_branch(&self, ctx: &NodeContext, subject: &Subject) -> Result<Done> {
        let event = self.event(&ctx.state);
        let (branch, sha) = (text(&event["branch"]), text(&event["sha"]));
        if branch.is_empty() || sha.is_empty() {
            return Err(Error::Invalid("the event is about no pull request, and names no branch and commit".into()));
        }
        let repo = Repo::parse(&subject.repo)?;
        let client = self.github.client_for(&subject.installation, repo.as_str()).await?;
        let config = self.github.config().await?;
        let own_slug = config.as_ref().map(|c| c.app_slug.as_str()).unwrap_or_default();
        let patient = Patient {
            github: &self.github,
            client: &client,
            repo: &repo,
            number: 0,
            own_slug,
            run_id: &ctx.run_id,
            approvals: approvals(&ctx.state),
        };
        Ok(match self.blocked(&ctx.state, patient, &subject.installation).fix_branch(&branch, &sha).await? {
            Answer::Over(reason) => Done::Cancel(reason),
            Answer::Done(result) => Done::Result(result),
            Answer::Busy => Done::Result(json!({
                "status": "waiting", "number": null, "url": null, "reason": "another run opens the repair right now",
            })),
        })
    }

    fn blocked<'a>(&'a self, state: &Object, patient: Patient<'a>, installation: &'a str) -> Blocked<'a> {
        Blocked {
            patient,
            installation,
            rule: rule_of(state),
            diagnosis: render(self.config.diagnosis.as_ref(), state),
            fallback_app: self.options.fallback_app.as_deref(),
            workflow: &self.workflow,
        }
    }

    /// Let the pull request wait for a repair of its base branch.
    async fn fix_base(&self, ctx: &NodeContext, patient: Patient<'_>, waiting: Waiting) -> Result<Done> {
        let every = self.every(&ctx.state)?;
        let failed = match self.blocked(&ctx.state, patient, &waiting.subject.installation).fix().await {
            Ok(Answer::Over(reason)) => return Ok(Done::Cancel(reason)),
            Ok(Answer::Done(result)) => return Ok(Done::Result(result)),
            Ok(Answer::Busy) => None,
            Err(error) if error.error.is_transient() => Some(error.error),
            Err(error) => return Err(error.into()),
        };
        waiting.later(every).ok_or_else(|| {
            let busy = "another run still opens the repair of the base branch";
            failed.unwrap_or_else(|| Error::Conflict(busy.into()))
        })
    }
}
