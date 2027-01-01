//! `check_moved`: whether the base branch is why work was turned down.

use carrier_core::{json, Result, Value};
use carrier_graph::NodeContext;

use super::{Done, GitHubNode, Waiting};
use crate::github::api::{Installation, Repo};
use crate::github::pull_guard::{state_of, PullState};
use crate::github::readiness::{self, Verdict};
use crate::shared::http::ApiResult;
use crate::shared::json::text;
use crate::shared::steps::render;

enum Look {
    Over(String),
    Done(Value),
    /// GitHub is still merging both to see whether they conflict; the answer
    /// if it does not get done.
    Wait(Value),
}

/// `reason` is empty and not null: a comment shows null as "None".
fn current(base_sha: &str) -> Value {
    json!({"status": "current", "conflict": false, "base_sha": base_sha, "reason": ""})
}

/// Outdated only when both hold: the base branch has commits that were not
/// there at `since` and are not in the head, and something is wrong that they
/// can have caused, a conflict or a red check. Other objections stay the same
/// on every base branch.
async fn look(client: &Installation, repo: &Repo, number: u64, since: &str, own_slug: &str) -> ApiResult<Look> {
    let pr = client.pull(repo, number).await?;
    if let PullState::Over(reason) = state_of(&pr, repo, number) {
        return Ok(Look::Over(reason));
    }
    let (base, head_sha) = (text(&pr["base"]["ref"]), text(&pr["head"]["sha"]));
    let base_sha = client.branch_sha(repo, &base).await?;
    let is_same = since.is_empty() || base_sha.eq_ignore_ascii_case(since);
    if is_same || client.compare(repo, &base_sha, &head_sha).await?.behind == 0 {
        return Ok(Look::Done(current(&base_sha)));
    }
    let outdated = |conflict: bool, what: &str| {
        let reason = format!("{base} moved on during the work, and this pull request {what} now.");
        json!({"status": "outdated", "conflict": conflict, "base_sha": base_sha, "reason": reason})
    };
    if pr["mergeable"] == false {
        return Ok(Look::Done(outdated(true, "conflicts with it")));
    }
    let checks = readiness::checks(client, repo, &head_sha, own_slug).await?.unwrap_or_default();
    if checks.iter().any(|check| check.verdict == Verdict::Red) {
        return Ok(Look::Done(outdated(false, "has failing checks and lacks its new commits")));
    }
    Ok(if pr["mergeable"].is_null() { Look::Wait(current(&base_sha)) } else { Look::Done(current(&base_sha)) })
}

impl GitHubNode {
    pub(super) async fn check_moved(
        &self,
        ctx: &NodeContext,
        client: &Installation,
        repo: &Repo,
        waiting: Waiting,
    ) -> Result<Done> {
        let every = self.every(&ctx.state)?;
        let since = render(self.config.since.as_ref(), &ctx.state);
        let config = self.github.config().await?;
        let own_slug = config.as_ref().map(|c| c.app_slug.as_str()).unwrap_or_default();
        let answer = |mut result: Value| {
            result["rounds_left"] = self.rounds_left(ctx);
            Ok(Done::Result(result))
        };
        let so_far = match look(client, repo, waiting.number, &since, own_slug).await {
            Ok(Look::Over(reason)) => return Ok(Done::Cancel(reason)),
            Ok(Look::Done(result)) => return answer(result),
            Ok(Look::Wait(result)) => Ok(result),
            Err(error) if error.error.is_transient() => Err(error.error),
            Err(error) => return Err(error.into()),
        };
        match waiting.later(every) {
            Some(later) => Ok(later),
            None => answer(so_far?),
        }
    }
}
