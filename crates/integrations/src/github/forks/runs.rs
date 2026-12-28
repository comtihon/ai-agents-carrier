//! Which runs work on a fork: no work is done twice, and none for ever.

use std::time::Duration;

use carrier_core::model::{Run, RunStatus};
use carrier_core::ports::StartRun;
use carrier_core::{json, Error, Object, Result, Value};
use chrono::Utc;

use super::update::{Lagging, Updater};
use crate::github::events::{EventKind, GitHubEvent};
use crate::github::router::{attempt_key, head_key};
use crate::shared::http::ApiResult;
use crate::shared::json::text;

/// How often a run for the same work is tried when it breaks off.
const ATTEMPTS: u64 = 3;
/// Runs for one pull request, or checks since the last update of one fork.
/// Upstream moves on every day; work nobody merges must not go on for ever.
pub(super) const MAX_RUNS: u32 = 10;
/// How long carrier remembers what it did.
pub(super) const REMEMBER: Duration = Duration::from_secs(90 * 24 * 3600);

/// What the runs for one piece of work came to.
pub(super) enum Earlier {
    /// None decided; the key of the next one.
    Free(String),
    Active(Run),
    /// It completed.
    Decided(Run),
    /// They all broke off.
    GivenUp,
}

/// What a run is about: this pull request at `head`, for these two commits.
pub(super) fn work_on(lagging: &Lagging, pr: &Value) -> String {
    let number = pr["number"].as_u64().unwrap_or_default();
    let pull = head_key(lagging.fork.repo.as_str(), number, &lagging.tip.sha);
    format!("{pull}:onto-{}:at-{}", lagging.commits.ours, text(&pr["head"]["sha"]))
}

impl Updater<'_> {
    pub async fn earlier(&self, workflow_id: &str, work: &str) -> Result<Earlier> {
        for attempt in 0..ATTEMPTS {
            let key = attempt_key(work, attempt);
            match self.router.runs.find_by_dedup_key(workflow_id, &key).await? {
                None => return Ok(Earlier::Free(key)),
                Some(run) if !run.status.is_terminal() => return Ok(Earlier::Active(run)),
                Some(run) if run.status == RunStatus::Completed => return Ok(Earlier::Decided(run)),
                Some(_) => {}
            }
        }
        Ok(Earlier::GivenUp)
    }

    /// Whether another run for `what` may start: the claim it holds then, to be
    /// released if it does not.
    pub async fn take_slot(&self, what: &str) -> Result<Option<String>> {
        for number in 1..=MAX_RUNS {
            let slot = format!("fork:{what}{number}");
            if self.router.github.claims.claim(&slot, REMEMBER).await? {
                return Ok(Some(slot));
            }
        }
        Ok(None)
    }

    /// The runs of `old` count for `new` as well, which replaces it.
    pub async fn inherit_slots(&self, old: &str, new: &str) -> Result<()> {
        let claims = &self.router.github.claims;
        for number in 1..=MAX_RUNS {
            if claims.is_held(&format!("fork:{old}{number}")).await? {
                claims.claim(&format!("fork:{new}{number}"), REMEMBER).await?;
            }
        }
        Ok(())
    }

    /// The outcome of what `slot` was taken for, which is free again if that
    /// failed.
    pub async fn using_slot<T, E: From<Error>>(&self, slot: &str, outcome: Result<T, E>) -> Result<T, E> {
        if outcome.is_err() {
            self.router.github.claims.release(slot).await?;
        }
        outcome
    }

    /// Refuse before anything is written that only a run can finish.
    pub async fn check_start(&self) -> Result<()> {
        let id = self.workflow_id;
        self.router.starter.check(id).await.map_err(|error| match error {
            Error::Conflict(why) | Error::NotFound(why) => {
                Error::Conflict(format!("the workflow '{id}' cannot be started: {why}"))
            }
            other => other,
        })
    }

    /// Start a run of `workflow_id` about `event` with some more facts.
    pub async fn start(
        &self,
        workflow_id: &str,
        event: &GitHubEvent,
        lagging: &Lagging,
        more: Object,
        key: String,
    ) -> Result<String> {
        let mut payload = event.to_object();
        payload.extend(facts(lagging));
        payload.extend(more);
        let info = json!({"source": "github", "event": "fork_update", "triggered_at": Utc::now().to_rfc3339()});
        let request = StartRun {
            workflow_id: workflow_id.to_owned(),
            user_request: event.request_text(),
            state: Object::from_iter([
                ("trigger_payload".to_owned(), payload.into()),
                ("trigger_info".to_owned(), info),
            ]),
            pr_head_dedup_key: Some(key.clone()),
            ..StartRun::default()
        };
        match self.router.starter.start(request).await {
            Err(Error::Conflict(why)) => {
                // Started by a pass that broke off before it could say so.
                let known = self.router.runs.find_by_dedup_key(workflow_id, &key).await?;
                known
                    .map(|run| run.id)
                    .ok_or_else(|| Error::Conflict(format!("the workflow '{workflow_id}' cannot be started: {why}")))
            }
            other => other,
        }
    }

    /// Start the workflow that merges, repairs and validates.
    pub async fn start_update(&self, lagging: &Lagging, pr: &Value, key: String) -> ApiResult<String> {
        let mut event = GitHubEvent::new(EventKind::PullRequest, lagging.fork.repo.as_str());
        event.set_pull_request(pr);
        event.action = "synchronize".into();
        let mut brief = carrier_expr::render(self.brief, &facts(lagging));
        brief += &self.note_for_agents(lagging, &text(&pr["head"]["sha"])).await?;
        let more = Object::from_iter([("brief".to_owned(), brief.into())]);
        Ok(self.start(self.workflow_id, &event, lagging, more, key).await?)
    }
}

/// `upstream` and `fork`, as templates name them.
fn facts(lagging: &Lagging) -> Object {
    let Lagging { fork, tip, commits, .. } = lagging;
    let upstream = json!({"repo": tip.repo, "name": tip.name, "sha": tip.sha, "last_common": commits.base});
    Object::from_iter([
        ("upstream".to_owned(), upstream),
        ("fork".to_owned(), json!({"repo": fork.repo.as_str(), "target": fork.target})),
    ])
}
