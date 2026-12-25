//! What has to pass before anything of upstream gets into a fork.
//!
//! GitHub runs workflow files as soon as they are pushed, with the secrets of
//! the fork. So upstream's changes of files Actions run are looked at first:
//! fixed rules, then an agent that can only read. What they do not pass is for
//! a person. Without such a change nothing of this costs anything.

use carrier_core::model::{Run, StepStatus};
use carrier_core::{json, Object, Value};

use super::runs::{Earlier, MAX_RUNS};
use super::update::{Lagging, Updater};
use crate::github::events::{EventKind, GitHubEvent};
use crate::github::sync::{Incoming, News};
use crate::shared::http::ApiResult;
use crate::shared::json::text;

/// The step of the checking workflow that only a pass leads to.
const PASSED: &str = "passed";
/// Where that workflow keeps what the agents answered.
const ANSWER: &str = "guard";

pub(super) enum Passage {
    /// It may be pushed, exactly as it was read.
    Go,
    /// This run looks at it.
    Wait(String),
    Ask(Question),
}

/// What a person has to decide.
pub(super) struct Question {
    pub incoming: Incoming,
    pub why: String,
}

impl Updater<'_> {
    pub async fn gate(&self, lagging: &Lagging, news: &News) -> ApiResult<Passage> {
        let Some(incoming) = news.incoming.as_ref().filter(|_| !lagging.is_allowed) else {
            return Ok(Passage::Go);
        };
        let ask = |why: String| Ok(Passage::Ask(Question { incoming: incoming.clone(), why }));
        if let Some(why) = &incoming.refused {
            return ask(why.clone());
        }
        let Some(workflow) = self.check_workflow_id else {
            return ask("no workflow checks such changes: `check_workflow_id` of the step is empty".into());
        };
        let repo = lagging.fork.repo.as_str().to_lowercase();
        // The same change of the same files was decided once, in whatever commit it comes.
        let key = match self.earlier(workflow, &format!("fork-check:{repo}:{}", incoming.digest)).await? {
            Earlier::Free(key) => key,
            Earlier::Active(run) => return Ok(Passage::Wait(run.id)),
            Earlier::GivenUp => return ask("the runs that should check it broke off".into()),
            Earlier::Decided(run) => {
                let run = self.router.runs.get(&run.id).await?.unwrap_or(run);
                return if has_passed(&run) { Ok(Passage::Go) } else { ask(objection(&run)) };
            }
        };
        let Some(slot) = self.take_slot(&format!("check:{repo}:{}:", lagging.commits.base)).await? else {
            return ask(format!("{MAX_RUNS} such changes were checked since the last update"));
        };
        let mut event = GitHubEvent::new(EventKind::Push, lagging.fork.repo.as_str());
        event.branch.clone_from(&lagging.fork.target);
        event.sha.clone_from(&lagging.tip.sha);
        event.action = "fork_update".into();
        let change = json!({"files": incoming.files, "diff": incoming.diff});
        let more = Object::from_iter([("change".to_owned(), change)]);
        let started = self.start(workflow, &event, lagging, more, key).await;
        Ok(Passage::Wait(self.using_slot(&slot, started).await?))
    }
}

fn has_passed(run: &Run) -> bool {
    run.step_statuses.get(PASSED) == Some(&StepStatus::Finished)
}

/// What the agent said against it.
fn objection(run: &Run) -> String {
    let jobs = run.state.get(ANSWER).and_then(|answer| answer["jobs"].as_object());
    let said = |job: &Value| {
        let feedback = text(&job["output"]["feedback"]);
        if feedback.is_empty() {
            text(&job["output"]["summary"])
        } else {
            feedback
        }
    };
    let said = jobs.into_iter().flat_map(|jobs| jobs.values()).map(said).rfind(|said| !said.is_empty());
    said.unwrap_or_else(|| "the reviewer did not pass it and gave no reason".into())
}
