//! What has to pass before anything of upstream gets into a fork.
//!
//! GitHub runs workflow files as soon as they are pushed, with the secrets of
//! the fork. So upstream's changes of files Actions run are looked at first:
//! fixed rules, then an agent that can only read. What does not pass, or what
//! nobody could decide, is left out, and the update goes on without it. Without
//! such a change nothing of this costs anything.

use carrier_core::model::{Run, StepStatus};
use carrier_core::{json, Object, Value};

use super::runs::{Earlier, MAX_RUNS, REMEMBER};
use super::update::{Lagging, Look, State, Task, Updater, Working};
use crate::github::api::Repo;
use crate::github::events::{EventKind, GitHubEvent};
use crate::github::sync::{Commits, News, Review};
use crate::shared::http::ApiResult;
use crate::shared::json::text;

/// The step of the checking workflow that only a pass leads to.
const PASSED: &str = "passed";
/// Where that workflow keeps what the agents answered.
const ANSWER: &str = "guard";

enum Verdict {
    Passed,
    /// This run looks at it.
    Wait(String),
    /// Refused, or nobody could decide.
    LeftOut(String),
}

/// Has why a file stays in the fork as `version`.
fn reason_key(repo: &Repo, version: &str) -> String {
    format!("fork-left-out:{}:{version}", repo.as_str().to_lowercase())
}

impl Updater<'_> {
    /// What `commits` bring, of which everything that did not pass is left out.
    /// The inner error is what happens instead.
    pub async fn news(&self, lagging: &Lagging, commits: &Commits) -> ApiResult<Result<News, Look>> {
        let repo = &lagging.fork.repo;
        let Some(mut news) = News::read(&lagging.client, repo, commits).await? else {
            let why = "it has more files than GitHub lists, so carrier cannot tell what Actions would run";
            return Ok(Err(lagging.done(State::Failed, Some(why.to_owned()))));
        };
        // Until the update is merged the same change comes again, maybe with others.
        for path in news.incoming.paths() {
            if let Some(why) = self.why_left_out(repo, &news.version_here(&path)).await? {
                news.leave_out(&path, &why);
            }
        }
        let verdict = match news.incoming.review() {
            None => Verdict::Passed,
            Some(Err(why)) => Verdict::LeftOut(why),
            Some(Ok(review)) => self.verdict_on(lagging, &review).await?,
        };
        match verdict {
            Verdict::Passed => {}
            Verdict::Wait(run_id) => {
                let task = Task::Check { listed: lagging.listed };
                return Ok(Err(Look::Working(Working { run_id, repo: repo.as_str().to_owned(), task })));
            }
            Verdict::LeftOut(why) => news.incoming.paths().iter().for_each(|path| news.leave_out(path, &why)),
        }
        news.settle();
        for (path, why) in news.left_out() {
            let key = reason_key(repo, &news.version_here(path));
            self.router.github.claims.note(&key, why, REMEMBER).await?;
        }
        Ok(Ok(news))
    }

    /// Why a file was left out while the fork had `version` of it.
    pub async fn why_left_out(&self, repo: &Repo, version: &str) -> ApiResult<Option<String>> {
        Ok(self.router.github.claims.noted(&reason_key(repo, version)).await?)
    }

    async fn verdict_on(&self, lagging: &Lagging, review: &Review) -> ApiResult<Verdict> {
        let left_out = |why: &str| Ok(Verdict::LeftOut(why.to_owned()));
        let Some(workflow) = self.check_workflow_id else {
            return left_out("no workflow checks such changes: `check_workflow_id` of the step is empty");
        };
        let repo = lagging.fork.repo.as_str().to_lowercase();
        // The same change of the same files was decided once, in whatever commit it comes.
        let key = match self.earlier(workflow, &format!("fork-check:{repo}:{}", review.digest)).await? {
            Earlier::Free(key) => key,
            Earlier::Active(run) => return Ok(Verdict::Wait(run.id)),
            Earlier::GivenUp => return left_out("the runs that should check it broke off"),
            Earlier::Decided(run) => {
                let run = self.router.runs.get(&run.id).await?.unwrap_or(run);
                return if has_passed(&run) { Ok(Verdict::Passed) } else { left_out(&objection(&run)) };
            }
        };
        let Some(slot) = self.take_slot(&format!("check:{repo}:{}:", lagging.commits.base)).await? else {
            return left_out(&format!("{MAX_RUNS} such changes were checked since the last update"));
        };
        let mut event = GitHubEvent::new(EventKind::Push, lagging.fork.repo.as_str());
        event.branch.clone_from(&lagging.fork.target);
        event.sha.clone_from(&lagging.tip.sha);
        event.action = "fork_update".into();
        let change = json!({"files": review.files, "diff": review.diff});
        let more = Object::from_iter([("change".to_owned(), change)]);
        let started = self.start(workflow, &event, lagging, more, key).await;
        Ok(Verdict::Wait(self.using_slot(&slot, started).await?))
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
