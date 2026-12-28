//! Has the pull request a run works on been closed meanwhile?

use carrier_core::model::Run;
use carrier_core::Value;

use super::api::{Installation, Repo};
use super::router::trigger_pull;
use super::settings::GitHub;
use crate::shared::http::ApiResult;
use crate::shared::json::text;

/// Whether `login` opened the pull request.
pub(super) fn is_by(pr: &Value, login: &str) -> bool {
    text(&pr["user"]["login"]).eq_ignore_ascii_case(login)
}

/// The state of a pull request that is still open, or the reason to stop.
pub(super) enum PullState {
    Open(String),
    Over(String),
}

pub(super) async fn pull_state(client: &Installation, repo: &Repo, number: u64) -> ApiResult<PullState> {
    Ok(state_of(&client.pull(repo, number).await?, repo, number))
}

/// [`pull_state`] of a pull request that was just read.
pub(super) fn state_of(pr: &Value, repo: &Repo, number: u64) -> PullState {
    let merged = pr["merged"] == true;
    let state = text(&pr["state"]).to_lowercase();
    if merged || state == "closed" {
        let how = if merged { "merged" } else { "closed" };
        return PullState::Over(format!("PR #{number} in {} is {how} — nothing to do", repo.as_str()));
    }
    PullState::Open(if state.is_empty() { "open".into() } else { state })
}

/// Why the run of `trigger` has nothing left to do. Fails open: without a pull
/// request, or when GitHub cannot say, work goes on. A run about a `closed`
/// event wants the pull request closed.
pub(super) async fn over(github: &GitHub, trigger: &Value) -> Option<String> {
    if text(&trigger["action"]).eq_ignore_ascii_case("closed") {
        return None;
    }
    let (repo, number, installation) = trigger_pull(trigger)?;
    let state = async {
        let client = github.client_for(&installation, repo.as_str()).await?;
        pull_state(&client, &repo, number).await
    };
    match state.await {
        Ok(PullState::Over(reason)) => Some(reason),
        Ok(PullState::Open(_)) => None,
        Err(error) => {
            tracing::warn!(repo = repo.as_str(), number, %error, "could not check the pull request; continuing");
            None
        }
    }
}

/// Whether a run that waited (for an agent, a person or quota) should be
/// cancelled instead of continued, because its pull request was closed or
/// merged; the reason. A trigger with `skip_if_pr_closed: false` opts out.
pub async fn closed_pull_request(github: &GitHub, run: &Run) -> Option<String> {
    let steps = run.workflow_definition.as_ref().map(|d| crate::shared::json::items(&d["steps"])).unwrap_or_default();
    let opted_out = steps.iter().any(|s| s["type"] == super::steps::TRIGGER_TYPE && s["skip_if_pr_closed"] == false);
    if opted_out {
        return None;
    }
    over(github, run.state.get("trigger_payload")?).await
}
