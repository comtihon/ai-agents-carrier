//! The issue in a fork that asks a person about files Actions would run.
//!
//! One for each fork: it is edited when upstream goes on, closed when nothing
//! is open any more, and opened again for another change. Closing it by hand
//! leaves the change out. A comment lets exactly one commit through.

use carrier_core::{json, Value};
use reqwest::Method;

use super::gate::Question;
use super::runs::REMEMBER;
use super::update::{Lagging, Updater};
use crate::github::api::{encoded, Installation, Repo};
use crate::github::apps::Needs;
use crate::shared::http::{ApiError, ApiResult};
use crate::shared::json::{cut, items, text};

const LABEL: &str = "carrier-fork-update";
const TITLE: &str = "carrier: upstream changed files that GitHub Actions run";
/// What a comment begins with that lets a commit through.
const ALLOW: &str = "carrier allow ";
/// An issue holds 65536 characters; the diff has a limit of its own.
const MAX_TEXT: usize = 8000;
const PAGE: usize = 100;
const MAX_PAGES: usize = 10;

/// How a question stands.
pub(super) struct Asked {
    pub url: String,
    /// Somebody closed the issue: this change is to be left out.
    pub is_declined: bool,
    /// Commits people let through, latest last.
    pub allowed: Vec<String>,
}

/// Hidden in the issue: what it is about. Empty when nothing is open.
fn marker(digest: &str) -> String {
    format!("<!-- carrier:fork-update {digest} -->")
}

/// `text` as a block nothing in it can end; GitHub notifies nobody named there.
fn fenced(kind: &str, text: &str) -> String {
    let longest = text.split(|c| c != '`').map(str::len).max().unwrap_or_default();
    let fence = "`".repeat(longest.max(2) + 1);
    format!("{fence}{kind}\n{}\n{fence}", text.trim_end())
}

fn is_sha(text: &str) -> bool {
    text.len() == 40 && text.bytes().all(|b| b.is_ascii_hexdigit())
}

/// The commit a comment names after [`ALLOW`], in a line of its own.
fn allowed_in(comment: &str) -> Option<String> {
    let sha = comment.lines().find_map(|line| line.trim().strip_prefix(ALLOW))?.trim();
    is_sha(sha).then(|| sha.to_ascii_lowercase())
}

fn body(lagging: &Lagging, question: &Question, web_url: &str) -> String {
    let Lagging { fork, tip, commits, .. } = lagging;
    let Question { incoming, why } = question;
    let (last, sha) = (&commits.base, &tip.sha);
    let files = if incoming.files.is_empty() { "(not known)".to_owned() } else { incoming.files.join("\n") };
    let diff = if incoming.diff.is_empty() {
        String::new()
    } else {
        format!("\n\nThe change of files that exist already:\n\n{}", fenced("diff", &incoming.diff))
    };
    format!(
        "{marker}\ncarrier does not bring `{target}` up to date yet. `{name}` of {repo} changes files that GitHub \
         Actions run here, with the secrets of this repository, as soon as they are pushed. Nothing of it was \
         pushed.\n\n**Commit** {sha}\n\n**Files**\n\n{files}\n\n**Why carrier does not decide this itself**\n\n\
         {why}\n\n**What to look at**: {web_url}/{repo}/compare/{last}...{sha}, or in a clone that has upstream\n\n\
         {command}\n\n**To let exactly this commit through**, somebody who may write to this repository comments\n\n\
         {allow}\n\nThe next pass brings it. **To leave the change out**, close this issue; carrier asks again when \
         upstream changes these files again.{diff}",
        marker = marker(&incoming.digest),
        target = fork.target,
        name = tip.name.replace('`', ""),
        repo = tip.repo,
        files = fenced("", &cut(&files, MAX_TEXT)),
        why = fenced("", &cut(why, MAX_TEXT)),
        command = fenced("", &format!("git diff {last} {sha} -- .github '*action.y*ml'")),
        allow = fenced("", &format!("{ALLOW}{sha}")),
    )
}

impl Installation {
    async fn fork_issue(&self, repo: &Repo, author: &str) -> ApiResult<Option<Value>> {
        let path = format!("/repos/{}/issues?state=all&labels={}&per_page={PAGE}", repo.as_str(), encoded(LABEL));
        let found = self.get(&path, "listing issues").await?;
        // Anybody with triage access can add the label.
        let is_ours = |issue: &&Value| issue["user"]["login"] == author && issue["pull_request"].is_null();
        Ok(items(&found).iter().find(is_ours).cloned())
    }

    /// Commits that people who may write to `repo` let through.
    async fn allowed_commits(&self, repo: &Repo, number: u64) -> ApiResult<Vec<String>> {
        let mut allowed = Vec::new();
        for page in 1..=MAX_PAGES {
            let path = format!("/repos/{}/issues/{number}/comments?per_page={PAGE}&page={page}", repo.as_str());
            let comments = self.get(&path, "reading the comments").await?;
            for comment in items(&comments).iter().filter(|comment| comment["user"]["type"] == "User") {
                let Some(sha) = allowed_in(&text(&comment["body"])) else { continue };
                if self.may_write(repo, &text(&comment["user"]["login"])).await? {
                    allowed.push(sha);
                }
            }
            if items(&comments).len() < PAGE {
                break;
            }
        }
        Ok(allowed)
    }

    async fn may_write(&self, repo: &Repo, login: &str) -> ApiResult<bool> {
        let path = format!("/repos/{}/collaborators/{}/permission", repo.as_str(), encoded(login));
        match self.get(&path, "reading a permission").await {
            // Everything above writing is told as `admin`, maintaining as `write`.
            Ok(view) => Ok(matches!(text(&view["permission"]).as_str(), "admin" | "write")),
            Err(error) if error.is(404) => Ok(false),
            Err(error) => Err(error),
        }
    }

    async fn edit_issue(&self, repo: &Repo, number: &Value, change: Value) -> ApiResult<()> {
        let path = format!("/repos/{}/issues/{number}", repo.as_str());
        self.call(Method::PATCH, &path, "editing the issue", Some(change)).await.map(drop)
    }
}

impl Updater<'_> {
    /// Ask a person, or read the answer. The inner error says why carrier
    /// cannot ask.
    pub async fn ask(&self, lagging: &Lagging, question: &Question) -> ApiResult<Result<Asked, String>> {
        let repo = &lagging.fork.repo;
        match self.ask_in_issue(lagging, question).await {
            Ok(asked) => {
                self.router.github.claims.claim(&asked_key(repo), REMEMBER).await?;
                Ok(Ok(asked))
            }
            Err(error) if [403, 404, 410].iter().any(|status| error.is(*status)) => Ok(Err(format!(
                "upstream changed files that GitHub Actions run, and carrier cannot open an issue to ask about them \
                 ({error}): switch issues on in the settings of the repository, which new forks have off. {}",
                question.why
            ))),
            Err(error) => Err(error),
        }
    }

    async fn ask_in_issue(&self, lagging: &Lagging, question: &Question) -> ApiResult<Asked> {
        let (main, repo) = (&lagging.client, &lagging.fork.repo);
        let github = &self.router.github;
        let author = format!("{}[bot]", github.app_slug().await?);
        let web_url = github.require().await?.web_url.clone();
        let body = body(lagging, question, web_url.trim_end_matches('/'));
        let client = github.writer(None, main, repo, &Needs::TALK).await?.map_err(|why| ApiError::refused(403, why))?;
        let Some(issue) = main.fork_issue(repo, &author).await? else {
            let new = json!({"title": TITLE, "body": body, "labels": [LABEL]});
            let path = format!("/repos/{}/issues", repo.as_str());
            let issue = client.call(Method::POST, &path, "opening an issue", Some(new)).await?;
            return Ok(Asked { url: text(&issue["html_url"]), is_declined: false, allowed: Vec::new() });
        };
        let number = &issue["number"];
        let is_same_change = text(&issue["body"]).starts_with(&marker(&question.incoming.digest));
        let asked = Asked {
            url: text(&issue["html_url"]),
            is_declined: issue["state"] == "closed" && is_same_change,
            allowed: main.allowed_commits(repo, number.as_u64().unwrap_or_default()).await?,
        };
        if !asked.is_declined && (issue["state"] == "closed" || !is_same_text(&text(&issue["body"]), &body)) {
            client.edit_issue(repo, number, json!({"body": body, "state": "open"})).await?;
        }
        Ok(asked)
    }

    /// Nothing is left to decide: close the issue, if there is one.
    pub async fn settle(&self, lagging: &Lagging) -> ApiResult<()> {
        let (main, repo, github) = (&lagging.client, &lagging.fork.repo, &self.router.github);
        if !github.claims.is_held(&asked_key(repo)).await? {
            return Ok(());
        }
        let author = format!("{}[bot]", github.app_slug().await?);
        if let Some(issue) = main.fork_issue(repo, &author).await?.filter(|issue| issue["state"] == "open") {
            let writer = github.writer(None, main, repo, &Needs::TALK).await?;
            let client = writer.map_err(|why| ApiError::refused(403, why))?;
            let body = text(&issue["body"]);
            let rest = body.split_once('\n').map_or("", |(_, rest)| rest);
            // Without the digest the same change is a new question.
            let done =
                json!({"state": "closed", "state_reason": "completed", "body": format!("{}\n{rest}", marker(""))});
            client.edit_issue(repo, &issue["number"], done).await?;
        }
        Ok(github.claims.release(&asked_key(repo)).await?)
    }
}

/// Held while a fork may have an open issue, so that others are not searched.
fn asked_key(repo: &Repo) -> String {
    format!("fork-asked:{}", repo.as_str().to_lowercase())
}

/// GitHub may give line ends back otherwise.
fn is_same_text(a: &str, b: &str) -> bool {
    a.lines().map(str::trim_end).eq(b.lines().map(str::trim_end))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nothing_ends_a_block_or_allows_by_accident() {
        assert_eq!(fenced("", "a"), "```\na\n```");
        assert_eq!(fenced("diff", "```\n@team ````x"), "`````diff\n```\n@team ````x\n`````");
        let sha = "0123456789abcdef0123456789ABCDEF01234567";
        assert_eq!(allowed_in(&format!("Looks fine.\ncarrier allow {sha}\n")), Some(sha.to_lowercase()));
        for text in
            [format!("> carrier allow {sha}"), "carrier allow 0123456".into(), format!("do not carrier allow {sha}")]
        {
            assert_eq!(allowed_in(&text), None, "{text}");
        }
    }
}
