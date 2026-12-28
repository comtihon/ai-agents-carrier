//! `forward_base`: the branch of a fork gets the update that was validated.

use serde::Serialize;

use super::{is_forbidden, no_permission, Commits, Writers};
use crate::github::api::{Installation, Repo};
use crate::github::forks::BRANCH;
use crate::github::pull_guard::is_by;
use crate::shared::http::ApiResult;
use crate::shared::json::text;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(in crate::github) enum Ending {
    /// The base branch is at the head of the pull request, which GitHub shows
    /// as merged.
    Moved,
    /// Carrier writes to no such branch: the pull request has to be merged.
    Protected,
    /// The head or the base branch is another one than was validated.
    Outdated,
    Refused,
}

#[derive(Debug, Clone, Serialize)]
pub(in crate::github) struct Forwarded {
    pub status: Ending,
    pub reason: Option<String>,
}

fn answer(status: Ending, reason: impl Into<Option<String>>) -> ApiResult<Forwarded> {
    Ok(Forwarded { status, reason: reason.into() })
}

/// Move the base branch of an update of a fork to `validated`, its head, which
/// has to contain everything the branch has.
pub(in crate::github) async fn forward(
    client: &Installation,
    writers: &Writers<'_>,
    repo: &Repo,
    number: u64,
    validated: &str,
) -> ApiResult<Forwarded> {
    let pr = client.pull(repo, number).await?;
    let (head, base) = (text(&pr["head"]["sha"]), text(&pr["base"]["ref"]));
    if validated.is_empty() || head != validated {
        return answer(Ending::Outdated, format!("the head is {head}, not {validated}"));
    }
    let same_repo = text(&pr["head"]["repo"]["full_name"]).eq_ignore_ascii_case(repo.as_str());
    let is_ours = same_repo && text(&pr["head"]["ref"]).starts_with(BRANCH);
    if !is_ours || !is_by(&pr, &writers.github.own_bot().await?) {
        return answer(Ending::Refused, "this is no update of a fork that carrier opened".to_owned());
    }
    if pr["merged"] == true {
        return answer(Ending::Moved, None);
    }
    if text(&pr["state"]) != "open" {
        return answer(Ending::Refused, "the pull request was closed".to_owned());
    }
    if client.is_branch_protected(repo, &base).await? {
        return answer(Ending::Protected, format!("carrier does not write to '{base}'"));
    }
    let ours = client.branch_sha(repo, &base).await?;
    let compared = client.compare(repo, &ours, &head).await?;
    if compared.behind > 0 {
        return answer(Ending::Outdated, format!("'{base}' moved meanwhile"));
    }
    let commits = Commits { base: compared.merge_base, ours, theirs: head.clone() };
    let (base, head) = (&base, &head);
    let write = |writer: Installation| async move { writer.move_branch(repo, base, head).await };
    match writers.write(client, repo, &commits, write).await {
        Ok(()) => {
            tracing::info!(repo = repo.as_str(), branch = base, commit = head, "GitHub: the fork is up to date");
            answer(Ending::Moved, None)
        }
        Err(error) if is_forbidden(&error) => answer(Ending::Refused, no_permission(&error)),
        // It is not forced, so GitHub refuses when somebody was faster.
        Err(error) if error.is(422) || error.is(409) => answer(Ending::Outdated, error.to_string()),
        Err(error) => Err(error),
    }
}
