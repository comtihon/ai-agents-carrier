//! `read_change`: a proposed change in one piece, for the prompts of agents.
//!
//! Carrier reads it once and without a model, so that not every agent of a
//! later step has to. It is about exactly one commit and base branch.

use carrier_core::{json, Error, Result, Value};

use super::files::{masked, ChangedFile};
use super::host::{Change, FileDiff, Gap, Now, Review, State};
use super::page::Page;
use super::skip::SkipDiffs;

/// How often it is read at once when it changes meanwhile.
const ATTEMPTS: usize = 2;

/// What a step wants to know.
pub(super) struct Question<'a> {
    pub repo: &'a str,
    pub number: &'a str,
    /// The only head that counts; an empty text is none.
    pub expected_head: Option<&'a str>,
    /// The same for the base branch.
    pub expected_base: Option<&'a str>,
    /// Characters of each text.
    pub limit: usize,
    pub skip: &'a SkipDiffs,
}

pub(super) enum Look {
    Done(Value),
    /// The change was closed or merged.
    Over(String),
}

/// What carrier said about an earlier commit, and what came since.
struct Earlier {
    review: Option<Review>,
    since: Result<Vec<FileDiff>, Gap>,
}

async fn now(change: &dyn Change) -> Result<Result<State, String>> {
    Ok(match change.now().await? {
        Now::Over(reason) => Err(reason),
        Now::Open(state) => Ok(State {
            title: masked(&state.title),
            description: masked(&state.description.replace("\r\n", "\n")),
            ..state
        }),
    })
}

/// In doubt the whole change has to be reviewed again.
async fn earlier(change: &dyn Change, head: &str) -> Result<Earlier> {
    let review = match change.last_review().await? {
        Ok(review) => Review { text: masked(&review.text), ..review },
        Err(gap) => return Ok(Earlier { review: None, since: Err(gap) }),
    };
    let since = if review.commit.eq_ignore_ascii_case(head) {
        Err(Gap::SameCommit)
    } else if review.is_retargeted {
        Err(Gap::BaseChanged)
    } else {
        change.since(&review.commit, head).await?
    };
    Ok(Earlier { review: Some(review), since })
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
        "text": "carrier did not read the change request: it is not the expected one any more. There is nothing here to \
                 review.",
        "previous": null, "since": {"reason": Gap::Unknown, "files": [], "text": ""},
    })
}

/// Read the change and what carrier said about it before.
pub(super) async fn look(change: &dyn Change, question: &Question<'_>) -> Result<Look> {
    for _ in 0..ATTEMPTS {
        let before = match now(change).await? {
            Ok(state) => state,
            Err(over) => return Ok(Look::Over(over)),
        };
        if let Some(why) = mismatch(&before, question) {
            return Ok(Look::Done(outdated(&before, &why)));
        }
        let Some(files) = change.files(&before.head).await? else { continue };
        let earlier = earlier(change, &before.head).await?;
        match now(change).await? {
            Err(over) => return Ok(Look::Over(over)),
            Ok(after) if after == before => return Ok(Look::Done(answer(question, &before, &files, earlier))),
            Ok(_) => {}
        }
    }
    Err(Error::Unavailable("the change request changed while it was read, so nothing of it is certain".into()))
}

fn answer(question: &Question<'_>, now: &State, files: &[FileDiff], earlier: Earlier) -> Value {
    let files: Vec<ChangedFile> = files.iter().map(|file| ChangedFile::of(file, question.skip)).collect();
    let counted = now.count.and_then(|count| usize::try_from(count).ok());
    let page = Page {
        repo: question.repo,
        number: question.number,
        head: &now.head,
        base: &now.base,
        title: &now.title,
        description: &now.description,
        previous: earlier.review.as_ref(),
        only_new: false,
        total: counted.unwrap_or_default().max(files.len()),
        is_counted: counted.is_some_and(|count| count >= files.len()),
        files: &files,
        limit: question.limit,
    };
    let whole = page.write();
    let is_listed = counted == Some(files.len());
    let only_locks = is_listed && !files.is_empty() && files.iter().all(|file| file.only_lock);
    let since = earlier.since.and_then(|new| {
        let new: Vec<ChangedFile> = new.iter().map(|file| ChangedFile::of(file, question.skip)).collect();
        let written = Page { only_new: true, total: new.len(), is_counted: true, files: &new, ..page }.write();
        // A part that is missing here nobody would look at.
        if written.complete {
            Ok(written)
        } else {
            Err(Gap::TooLarge)
        }
    });
    let since = match since {
        Ok(written) => json!({"reason": null, "files": written.files, "text": written.text}),
        Err(gap) => json!({"reason": gap, "files": [], "text": ""}),
    };
    json!({
        "status": "read", "reason": null, "head_sha": now.head, "base_branch": now.base,
        "title": now.title, "description": now.description,
        "files": whole.files, "complete": whole.complete && is_listed, "only_locks_or_versions": only_locks,
        "text": whole.text, "previous": earlier.review, "since": since,
    })
}
