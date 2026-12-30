//! Approvals for the workflow in the repository that merges.
//!
//! A label says nothing about the commit it was meant for. So carrier's App
//! writes a comment that does, and the merge workflow takes the pull request
//! only at that commit and into that branch. Nobody else can write as the App:
//! [`harmless`] keeps the record out of what carrier says for others, and the
//! broker keeps it out of what agents write.

use carrier_core::{json, Value};
use reqwest::Method;

use super::api::{Installation, Repo};
use super::events::label_names;
use super::pull_guard::{is_by, state_of, PullState};
use crate::shared::http::ApiResult;
use crate::shared::json::{items, text};

/// For the merge workflow of the repository.
pub(super) const LABEL: &str = "carrier-approved";
/// Beginning of a record. The merge workflow in `packs/github/repository`
/// compares the whole first line.
const RECORD: &str = "<!-- carrier:approved ";
const WORD: &str = "carrier:approved";
const PAGE: usize = 100;
const MAX_PAGES: usize = 30;

/// What was validated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Validated<'a> {
    pub head: &'a str,
    pub base: &'a str,
}

impl Validated<'_> {
    fn first_line(self) -> String {
        format!("{RECORD}head={} base={} -->", self.head, self.base)
    }
}

/// The last thing carrier recorded about a pull request.
pub(super) struct Record {
    first_line: String,
    is_edited: bool,
}

impl Record {
    pub fn is_about(&self, validated: Validated<'_>) -> bool {
        !self.is_edited && self.first_line == validated.first_line()
    }

    pub fn is_edited(&self) -> bool {
        self.is_edited
    }

    /// The commit that was validated for `base`.
    pub fn head_for(&self, base: &str) -> Option<&str> {
        let head = self.first_line.strip_prefix(RECORD)?.strip_prefix("head=")?.split(' ').next()?;
        let is_whole = !head.is_empty() && self.first_line == Validated { head, base }.first_line();
        is_whole.then_some(head)
    }
}

pub(super) enum Approved {
    Done(Value),
    /// The pull request was closed or merged.
    Over(String),
}

/// Without characters nobody sees, which GitHub may drop.
fn visible(text: &str) -> String {
    let is_hidden = |c: char| {
        (c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
            || matches!(c, '\u{ad}' | '\u{200b}'..='\u{200f}' | '\u{2060}'..='\u{2064}' | '\u{feff}')
    };
    text.chars().filter(|c| !is_hidden(*c)).collect()
}

/// Whether `text` could pass for a record.
pub(super) fn looks_like_record(text: &str) -> bool {
    visible(text).to_ascii_lowercase().contains(WORD)
}

/// `text` as it may be written with carrier's name.
pub(super) fn harmless(text: &str) -> String {
    if !looks_like_record(text) {
        return text.to_owned();
    }
    let mut text = visible(text);
    while let Some(at) = text.to_ascii_lowercase().find(WORD) {
        text.replace_range(at..at + WORD.len(), "carrier approved");
    }
    text
}

/// The latest record `bot` wrote.
pub(super) async fn recorded(client: &Installation, repo: &Repo, number: u64, bot: &str) -> ApiResult<Option<Record>> {
    let mut last = None;
    for page in 1..=MAX_PAGES {
        let path = format!("/repos/{}/issues/{number}/comments?per_page={PAGE}&page={page}", repo.as_str());
        let listed = client.get(&path, "listing the comments").await?;
        let ours = items(&listed).iter().filter(|comment| is_by(comment, bot));
        for comment in ours {
            let body = text(&comment["body"]);
            if body.starts_with(RECORD) {
                let first_line = body.lines().next().unwrap_or_default().to_owned();
                last = Some(Record { first_line, is_edited: comment["created_at"] != comment["updated_at"] });
            }
        }
        if items(&listed).len() < PAGE {
            break;
        }
    }
    Ok(last)
}

/// Write down what was validated, unless the latest record says so already;
/// whether it was written.
pub(super) async fn record(
    client: &Installation,
    repo: &Repo,
    number: u64,
    validated: Validated<'_>,
    bot: &str,
) -> ApiResult<bool> {
    if recorded(client, repo, number, bot).await?.is_some_and(|record| record.is_about(validated)) {
        return Ok(false);
    }
    let Validated { head, base } = validated;
    let body = format!(
        "{}\ncarrier validated {head} for `{base}`. The approval is about this commit and this branch only.",
        validated.first_line()
    );
    let path = format!("/repos/{}/issues/{number}/comments", repo.as_str());
    client.call(Method::POST, &path, "recording the approval", Some(json!({"body": body}))).await?;
    Ok(true)
}

/// Approve the pull request if it still is what was validated.
pub(super) async fn approve(
    client: &Installation,
    repo: &Repo,
    number: u64,
    validated: Validated<'_>,
    bot: &str,
) -> ApiResult<Approved> {
    let pr = client.pull(repo, number).await?;
    if let PullState::Over(reason) = state_of(&pr, repo, number) {
        return Ok(Approved::Over(reason));
    }
    let (head, base) = (text(&pr["head"]["sha"]), text(&pr["base"]["ref"]));
    let refuse = |status: &str, reason: String| {
        Ok(Approved::Done(json!({"status": status, "head_sha": head, "base_branch": base, "reason": reason})))
    };
    if validated.base.is_empty() || validated.base != base {
        return refuse("retargeted", format!("the base branch is {base} now, not '{}'", validated.base));
    }
    if validated.head.is_empty() || validated.head != head {
        return refuse("outdated", format!("the head is {head} now, not '{}'", validated.head));
    }
    if record(client, repo, number, validated, bot).await? && label_names(&pr).iter().any(|name| name == LABEL) {
        // Only a label that is added starts the merge workflow.
        client.remove_label(repo, number, LABEL).await?;
    }
    client.add_labels(repo, number, &[LABEL.to_owned()]).await?;
    Ok(Approved::Done(json!({"status": "approved", "head_sha": head, "base_branch": base, "reason": null})))
}

#[cfg(test)]
#[path = "approval_tests.rs"]
mod tests;
