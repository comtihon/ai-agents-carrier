//! `read_change`: a pull request in one piece, for the prompts of agents.
//!
//! Carrier reads it once and without a model, so that not every agent of a
//! later step has to. It is about exactly one commit and base branch.

mod earlier;
mod files;
mod page;

use carrier_core::{json, Error, Value};

use super::api::{Installation, Repo};
use super::pull_guard::{state_of, PullState};
use super::reviews::Pull;
use crate::shared::http::ApiResult;
use crate::shared::json::{items, text};
use earlier::Gap;
use files::{masked, ChangedFile};
use page::Page;
pub(super) use page::{DEFAULT_LIMIT, LIMITS};

const PAGE: usize = 100;
/// GitHub lists no more.
const MAX_FILES: usize = 3000;
/// How often it is read at once when it changes meanwhile.
const ATTEMPTS: usize = 2;

/// What a step wants to know.
pub(super) struct Question<'a> {
    /// The only head that counts; an empty text is none.
    pub expected_head: Option<&'a str>,
    /// The same for the base branch.
    pub expected_base: Option<&'a str>,
    /// Characters of each text.
    pub limit: usize,
    /// The App whose reviews are carrier's.
    pub slug: &'a str,
}

pub(super) enum Look {
    Done(Value),
    /// The pull request was closed or merged.
    Over(String),
}

/// What must stay the same while the rest is read.
#[derive(Debug, PartialEq, Eq)]
struct State {
    head: String,
    base: String,
    title: String,
    description: String,
    count: Option<u64>,
}

async fn state(client: &Installation, repo: &Repo, number: u64) -> ApiResult<Result<State, String>> {
    let pr = client.pull(repo, number).await?;
    Ok(match state_of(&pr, repo, number) {
        PullState::Over(reason) => Err(reason),
        PullState::Open(_) => Ok(State {
            head: text(&pr["head"]["sha"]),
            base: text(&pr["base"]["ref"]),
            title: masked(&text(&pr["title"])),
            description: masked(&text(&pr["body"]).replace("\r\n", "\n")),
            count: pr["changed_files"].as_u64(),
        }),
    })
}

async fn listed(client: &Installation, repo: &Repo, number: u64) -> ApiResult<Vec<Value>> {
    let mut files = Vec::new();
    for page in 1..=MAX_FILES / PAGE {
        let path = format!("/repos/{}/pulls/{number}/files?per_page={PAGE}&page={page}", repo.as_str());
        let batch = client.get(&path, "listing the files of the pull request").await?;
        files.extend_from_slice(items(&batch));
        if items(&batch).len() < PAGE {
            break;
        }
    }
    Ok(files)
}

/// Whether the entry is about `head`. After a push GitHub can still list the
/// files of the commit before. A removed file is linked where it last was.
fn is_at(file: &Value, head: &str) -> bool {
    let commit = file["contents_url"].as_str().and_then(|url| url.rsplit_once("?ref=")).map(|(_, commit)| commit);
    file["status"] == "removed" || commit.is_none_or(|commit| commit.eq_ignore_ascii_case(head))
}

/// Why `now` is not what the step asked for.
fn mismatch(now: &State, question: &Question<'_>) -> Option<String> {
    if let Some(expected) = question.expected_head.filter(|expected| !expected.eq_ignore_ascii_case(&now.head)) {
        return Some(if expected.is_empty() {
            "expected_head_sha is empty, so no head is the expected one".to_owned()
        } else {
            format!("the head is {} now, not {expected}", now.head)
        });
    }
    let expected = question.expected_base.filter(|expected| *expected != now.base)?;
    Some(format!("the base branch is '{}' now, not '{expected}'", now.base))
}

/// The same fields as [`answer`]. The text says that there is nothing to
/// review, should it reach an agent all the same.
fn outdated(now: &State, reason: &str) -> Value {
    json!({
        "status": "outdated", "reason": reason, "head_sha": now.head, "base_branch": now.base,
        "title": now.title, "description": now.description, "files": [], "complete": false,
        "only_locks_or_versions": false,
        "text": "carrier did not read the pull request: it is not the expected one any more. There is nothing here to \
                 review.",
        "previous": null, "since": {"reason": Gap::Unknown, "files": [], "text": ""},
    })
}

/// Read the pull request and what carrier said about it before.
pub(super) async fn look(client: &Installation, repo: &Repo, number: u64, question: &Question<'_>) -> ApiResult<Look> {
    for _ in 0..ATTEMPTS {
        let before = match state(client, repo, number).await? {
            Ok(state) => state,
            Err(over) => return Ok(Look::Over(over)),
        };
        if let Some(why) = mismatch(&before, question) {
            return Ok(Look::Done(outdated(&before, &why)));
        }
        let files = listed(client, repo, number).await?;
        if !files.iter().all(|file| is_at(file, &before.head)) {
            continue;
        }
        let earlier = earlier::find(&Pull { client, repo, number }, question.slug, &before.head).await?;
        match state(client, repo, number).await? {
            Err(over) => return Ok(Look::Over(over)),
            Ok(after) if after == before => {
                return Ok(Look::Done(answer(repo, number, &before, &files, earlier, question.limit)))
            }
            Ok(_) => {}
        }
    }
    Err(Error::Unavailable("the pull request changed while it was read, so nothing of it is certain".into()).into())
}

fn answer(
    repo: &Repo,
    number: u64,
    now: &State,
    files: &[Value],
    earlier: earlier::Earlier,
    limit: usize,
) -> Value {
    let files: Vec<ChangedFile> = files.iter().map(ChangedFile::of).collect();
    let counted = now.count.and_then(|count| usize::try_from(count).ok());
    let page = Page {
        repo: repo.as_str(),
        number,
        head: &now.head,
        base: &now.base,
        title: &now.title,
        description: &now.description,
        previous: earlier.previous.as_ref(),
        only_new: false,
        total: counted.unwrap_or_default().max(files.len()),
        files: &files,
        limit,
    };
    let whole = page.write();
    let is_listed = counted == Some(files.len());
    let only_locks = is_listed && !files.is_empty() && files.iter().all(|file| file.only_lock);
    let since = earlier.since.and_then(|new| {
        let new: Vec<ChangedFile> = new.iter().map(ChangedFile::of).collect();
        let written = Page { only_new: true, total: new.len(), files: &new, ..page }.write();
        // A part that is missing here nobody would look at.
        if written.complete { Ok(written) } else { Err(Gap::TooLarge) }
    });
    let since = match since {
        Ok(written) => json!({"reason": null, "files": written.files, "text": written.text}),
        Err(gap) => json!({"reason": gap, "files": [], "text": ""}),
    };
    json!({
        "status": "read", "reason": null, "head_sha": now.head, "base_branch": now.base,
        "title": now.title, "description": now.description,
        "files": whole.files, "complete": whole.complete && is_listed, "only_locks_or_versions": only_locks,
        "text": whole.text, "previous": earlier.previous, "since": since,
    })
}

#[cfg(test)]
mod tests;
