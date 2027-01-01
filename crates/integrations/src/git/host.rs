//! What carrier needs of the place where changes are proposed and reviewed.

use async_trait::async_trait;
use carrier_core::{Result, Value};
use serde::Serialize;

/// Such a place: a git host, or plain git.
#[async_trait]
pub trait GitHost: Send + Sync {
    /// For messages.
    fn name(&self) -> &'static str;

    /// The step type that starts runs for its events, and the state key the
    /// event is under unless the trigger says otherwise.
    fn trigger(&self) -> (&'static str, &'static str);

    /// Whether carrier can use it. Otherwise another one is asked.
    async fn is_configured(&self) -> Result<bool>;

    async fn open(&self, wanted: &Wanted<'_>) -> Result<Box<dyn Change>>;
}

/// Which change.
pub struct Wanted<'a> {
    pub repo: &'a str,
    /// What the host calls it: a number, or a branch where there are none.
    pub number: &'a str,
    /// The event the run was started for, with what else the host put there;
    /// null without one. It can be about another change.
    pub event: &'a Value,
    /// Whose reviews are carrier's, if it has several names there.
    pub app: Option<&'a str>,
}

/// A change somebody proposed. All texts are as the host has them: not masked.
#[async_trait]
pub trait Change: Send + Sync {
    /// As it is now.
    async fn now(&self) -> Result<Now>;

    /// Its changed files; `None` while the host still has those of another
    /// commit than `head`. When there are more than the host tells, the
    /// `count` of [`State`] says so.
    async fn files(&self, head: &str) -> Result<Option<Vec<FileDiff>>>;

    /// Carrier's last review, only if it is certain that nobody else wrote or
    /// edited it. Without reviews: [`Gap::NoReview`].
    async fn last_review(&self) -> Result<Result<Review, Gap>>;

    /// The files that differ between `from` and `head`, only if that is
    /// certainly all that is new in the change.
    async fn since(&self, from: &str, head: &str) -> Result<Result<Vec<FileDiff>, Gap>>;
}

pub enum Now {
    Open(State),
    /// Closed or merged; the reason to stop.
    Over(String),
}

/// What must stay the same while the rest is read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct State {
    pub head: String,
    /// The branch it goes into.
    pub base: String,
    pub title: String,
    pub description: String,
    /// How many files it changes. Unless it is known nothing counts as complete.
    pub count: Option<u64>,
}

/// One changed file.
#[derive(Debug, Clone, Default)]
pub struct FileDiff {
    pub path: String,
    /// Before it was moved.
    pub previous: Option<String>,
    /// `added`, `modified`, `removed`, `renamed` or another word of the host.
    pub status: String,
    pub added: u64,
    pub removed: u64,
    /// The hunks, from the first `@@`; `None` if the host shows none.
    pub patch: Option<String>,
}

/// Carrier's last review.
#[derive(Debug, Clone, Serialize)]
pub struct Review {
    pub commit: String,
    /// `approve`, `request_changes` or `comment`, if known.
    pub verdict: Option<&'static str>,
    /// It was taken back.
    pub dismissed: bool,
    pub text: String,
    /// The change got another base branch since, or that was rewritten.
    #[serde(skip)]
    pub is_retargeted: bool,
}

/// Why there is no diff since the last review.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Gap {
    NoReview,
    /// Somebody else changed carrier's review.
    Edited,
    SameCommit,
    /// The reviewed commit is not in the branch any more.
    Rebased,
    BaseChanged,
    /// The base branch, or another one, was merged into it.
    BaseMerged,
    TooLarge,
    /// The host did not say what it takes to know.
    Unknown,
}
