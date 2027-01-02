//! Reviews of pull requests, given for exactly the commit and the base branch
//! that were reviewed.
//!
//! GitHub keeps counting an approval after a push unless the repository
//! dismisses stale ones, and always when the pull request gets another base
//! branch, so carrier takes back its own. A request for changes blocks until
//! the same App approves; carrier takes it back only when a later review passed,
//! never because of a push: nobody has looked again by then.

use carrier_core::{json, Error, Result, Value};
use carrier_steps::{EffectKey, Effects};
use reqwest::Method;
use serde::Deserialize;

use super::api::{Installation, Repo};
use super::pull_guard::{state_of, PullState};
use crate::shared::http::ApiResult;
use crate::shared::json::{items, text};

const PAGE: usize = 100;

/// What a review says. Fixed when the workflow is stored: which step runs is
/// for routes to decide, not for a text an agent wrote.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Verdict {
    Approve,
    Comment,
    RequestChanges,
}

impl Verdict {
    fn event(self) -> &'static str {
        match self {
            Self::Approve => "APPROVE",
            Self::Comment => "COMMENT",
            Self::RequestChanges => "REQUEST_CHANGES",
        }
    }
}

/// The pull request, and who writes to it.
pub(super) struct Pull<'a> {
    pub client: &'a Installation,
    pub repo: &'a Repo,
    pub number: u64,
}

pub(super) struct Review<'a> {
    pub verdict: Verdict,
    /// The commit that was reviewed.
    pub head: &'a str,
    /// The branch it was reviewed for: into another one the same commits are
    /// another change.
    pub base: &'a str,
    pub text: &'a str,
}

/// A pull request's head commit and base branch.
struct At {
    head: String,
    base: String,
}

pub(super) enum Submitted {
    Done(Value),
    /// The pull request was closed or merged.
    Over(String),
}

impl Pull<'_> {
    fn path(&self) -> String {
        format!("/repos/{}/pulls/{}/reviews", self.repo.as_str(), self.number)
    }

    async fn post(&self, review: &Review<'_>, verdict: Verdict) -> ApiResult<Value> {
        let body = json!({"commit_id": review.head, "event": verdict.event(), "body": review.text});
        self.client.call(Method::POST, &self.path(), "reviewing the pull request", Some(body)).await
    }

    async fn dismiss(&self, review: u64, why: &str) -> ApiResult<()> {
        let path = format!("{}/{review}/dismissals", self.path());
        let body = json!({"message": why, "event": "DISMISS"});
        self.client.call(Method::PUT, &path, "dismissing a review", Some(body)).await.map(drop)
    }

    /// Of the pull request as it is now.
    async fn now(&self) -> Result<Result<At, String>> {
        let pr = self.client.pull(self.repo, self.number).await?;
        Ok(match state_of(&pr, self.repo, self.number) {
            PullState::Over(reason) => Err(reason),
            PullState::Open(_) => Ok(At { head: text(&pr["head"]["sha"]), base: text(&pr["base"]["ref"]) }),
        })
    }
}

impl Review<'_> {
    /// Why it is not about the pull request as it is now.
    fn mismatch(&self, now: &At) -> Option<String> {
        if self.head.is_empty() || self.base.is_empty() {
            let field = if self.head.is_empty() { "expected_head_sha" } else { "expected_base_branch" };
            return Some(format!("{field} is empty, so nothing counts as reviewed"));
        }
        if !now.head.eq_ignore_ascii_case(self.head) {
            return Some(format!("the head is {} now, not {}", now.head, self.head));
        }
        (now.base != self.base).then(|| format!("the base branch is {} now, not {}", now.base, self.base))
    }
}

fn outdated(now: &At, reason: &str) -> Submitted {
    Submitted::Done(json!({"status": "outdated", "approved": false, "head_sha": now.head, "reason": reason}))
}

/// Whether people would see nothing of `text`: it has at most comments of
/// carrier's in front, `<!-- … -->`.
fn is_blank(text: &str) -> bool {
    let mut rest = text.trim();
    while let Some((_, after)) = rest.strip_prefix("<!--").and_then(|comment| comment.split_once("-->")) {
        rest = after.trim_start();
    }
    rest.is_empty()
}

/// Post `review` if the pull request still is what was reviewed. An approval
/// that a push or a new base branch overtook is taken back.
pub(super) async fn submit(
    pull: &Pull<'_>,
    review: &Review<'_>,
    (effects, key): (&Effects, &EffectKey),
) -> Result<Submitted> {
    if is_blank(review.text) {
        return Err(Error::Invalid("submit_review needs a non-empty text: there is no review to post".into()));
    }
    let before = match pull.now().await? {
        Ok(now) => now,
        Err(over) => return Ok(Submitted::Over(over)),
    };
    if let Some(why) = review.mismatch(&before) {
        if effects.recall(key).await?.is_none() {
            return Ok(outdated(&before, &why));
        }
    }
    let post = async {
        let (verdict, answer) = match pull.post(review, review.verdict).await {
            // GitHub lets nobody approve a pull request of their own.
            Err(refused) if refused.is(422) && review.verdict != Verdict::Comment => {
                tracing::info!(repo = pull.repo.as_str(), number = pull.number, %refused, "commenting instead");
                (Verdict::Comment, pull.post(review, Verdict::Comment).await?)
            }
            answer => (review.verdict, answer?),
        };
        Ok(json!({"id": answer["id"], "approved": verdict == Verdict::Approve}))
    };
    let posted = effects.once(key, post).await?;
    let approved = posted["approved"] == true;
    if approved {
        // Somebody may have pushed between the look and the approval.
        let now = match pull.now().await? {
            Ok(now) => now,
            Err(over) => return Ok(Submitted::Over(over)),
        };
        if let Some(why) = review.mismatch(&now) {
            let id = posted["id"].as_u64();
            let id = id.ok_or_else(|| Error::Upstream("GitHub's answer names no review".into()))?;
            pull.dismiss(id, "The pull request changed while carrier approved it.").await?;
            return Ok(outdated(&now, &why));
        }
    }
    Ok(Submitted::Done(json!({
        "status": "posted", "approved": approved, "review_id": posted["id"], "head_sha": review.head, "reason": null,
    })))
}

/// Which reviews no longer say anything.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Void<'a> {
    /// A new review decides.
    All,
    /// Those of other commits; and all of them unless the base branch is this
    /// one, if it is known.
    Outdated(Option<&'a str>),
}

/// Take back approvals of `slugs`, carrier's Apps. Requests for changes stay:
/// see [`lift`].
pub(super) async fn dismiss(pull: &Pull<'_>, slugs: &[String], void: Void<'_>) -> Result<Value> {
    let Ok(At { head, base }) = pull.now().await? else { return Ok(json!({"dismissed": [], "head_sha": null})) };
    let (all, why) = match void {
        Void::All => (true, "carrier is reviewing it again."),
        Void::Outdated(Some(reviewed)) if reviewed != base => (true, "The base branch changed after this approval."),
        Void::Outdated(_) => (false, "New commits were pushed after this approval."),
    };
    let mut dismissed = Vec::new();
    for (id, commit) in own_reviews(pull, slugs, "APPROVED").await? {
        if all || commit != head {
            pull.dismiss(id, why).await?;
            dismissed.push(id);
        }
    }
    Ok(json!({"dismissed": dismissed, "head_sha": head}))
}

/// Take back the requests for changes `slugs` made before review `passed`, which
/// found nothing to change. An approval of the same App replaces them by itself,
/// but not a comment, and not what another App of carrier's asked for.
pub(super) async fn lift(pull: &Pull<'_>, slugs: &[String], review: &Review<'_>, passed: u64) -> Result<()> {
    // Nobody has looked at what was pushed in the meantime.
    let current = matches!(pull.now().await?, Ok(now) if review.mismatch(&now).is_none());
    if current {
        for (id, _) in own_reviews(pull, slugs, "CHANGES_REQUESTED").await? {
            if id < passed {
                pull.dismiss(id, "A later review by carrier found nothing to change.").await?;
            }
        }
    }
    Ok(())
}

/// Id and commit of the reviews in `state` that `slugs` gave.
async fn own_reviews(pull: &Pull<'_>, slugs: &[String], state: &str) -> Result<Vec<(u64, String)>> {
    let all = all_own(pull, slugs).await?;
    let wanted = all.iter().filter(|review| review["state"] == state);
    Ok(wanted.filter_map(|review| Some((review["id"].as_u64()?, text(&review["commit_id"])))).collect())
}

/// One page of the reviews of a pull request, which GitHub lists oldest first.
pub(super) struct Page {
    /// Those carrier's Apps gave.
    pub own: Vec<Value>,
    /// Others may follow.
    pub is_full: bool,
    /// The number of the last page, if GitHub names a later one.
    pub last: Option<usize>,
}

pub(super) async fn page_of(pull: &Pull<'_>, slugs: &[String], page: usize) -> ApiResult<Page> {
    let path = format!("{}?per_page={PAGE}&page={page}", pull.path());
    let (listed, last) = pull.client.get_page(&path, "listing the reviews").await?;
    let is_ours = |review: &&Value| {
        let login = text(&review["user"]["login"]);
        slugs.iter().any(|slug| login.eq_ignore_ascii_case(&format!("{slug}[bot]")))
    };
    let own = items(&listed).iter().filter(is_ours).cloned().collect();
    Ok(Page { own, is_full: items(&listed).len() >= PAGE, last })
}

/// The reviews `slugs` gave, the oldest first.
pub(super) async fn all_own(pull: &Pull<'_>, slugs: &[String]) -> ApiResult<Vec<Value>> {
    let mut found = Vec::new();
    // All of them: the last ones count most, and GitHub lists them last.
    for page in 1.. {
        let listed = page_of(pull, slugs, page).await?;
        found.extend(listed.own);
        if !listed.is_full {
            break;
        }
    }
    Ok(found)
}

#[cfg(test)]
#[path = "reviews_tests.rs"]
mod tests;
