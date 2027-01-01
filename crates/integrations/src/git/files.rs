//! The changed files, and how much of their diffs there is to show.

use carrier_core::{json, Value};
use carrier_net::mask::masker;
use serde::Serialize;

use super::host::FileDiff;
use super::skip::SkipDiffs;

/// Only for files the host shows no text of.
const BINARY: [&str; 30] = [
    "png", "jpg", "jpeg", "gif", "webp", "ico", "bmp", "tiff", "avif", "pdf", "zip", "gz", "tgz", "bz2", "xz", "zst",
    "7z", "jar", "war", "whl", "exe", "dll", "so", "dylib", "wasm", "woff", "woff2", "ttf", "mp4", "mp3",
];

/// Why a diff is not shown, or not all of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Reason {
    LockFile,
    Generated,
    Vendored,
    /// The workflow does not want it shown.
    Configured,
    Binary,
    /// Nothing the host shows: binary, empty, moved, another mode.
    NoText,
    /// For the host.
    TooLarge,
    /// The size limit of the step.
    Limit,
}

impl Reason {
    pub fn describe(self) -> &'static str {
        match self {
            Self::LockFile => "lock file",
            Self::Generated => "generated file",
            Self::Vendored => "vendored file",
            Self::Configured => "left out by the settings of this workflow",
            Self::Binary => "binary file",
            Self::NoText => "no changed text: binary, empty, moved or another mode",
            Self::TooLarge => "too large for the git host to show",
            Self::Limit => "over the size limit of this text",
        }
    }

    /// Whether it is missing only for its size.
    pub fn is_size(self) -> bool {
        matches!(self, Self::TooLarge | Self::Limit)
    }
}

/// How much of a diff is shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Shown {
    Full,
    Part,
    None,
}

/// One changed file. Its texts are masked.
#[derive(Debug)]
pub(super) struct ChangedFile {
    pub path: String,
    /// Before it was moved.
    pub previous: Option<String>,
    pub status: String,
    pub added: u64,
    pub removed: u64,
    /// The diff at its borders, each from `@@` to the next.
    pub hunks: Vec<String>,
    /// Why there is less than the whole diff in `hunks`.
    pub missing: Option<Reason>,
    /// Nothing but versions a resolver wrote down changed, and the workflow
    /// does not want them to be read.
    pub only_lock: bool,
}

/// Lines of a patch always begin with a blank, `+`, `-` or `\`, so `@@` begins
/// a hunk and nothing else.
fn hunks(patch: &str) -> Vec<String> {
    let mut hunks: Vec<String> = Vec::new();
    for line in patch.split('\n') {
        match hunks.last_mut().filter(|_| !line.starts_with("@@")) {
            Some(hunk) => {
                hunk.push('\n');
                hunk.push_str(line);
            }
            None => hunks.push(line.to_owned()),
        }
    }
    hunks
}

pub(super) fn masked(text: &str) -> String {
    match masker().mask_known(Value::String(text.to_owned())) {
        Value::String(masked) => masked,
        _ => String::new(),
    }
}

impl ChangedFile {
    pub fn of(file: &FileDiff, skip: &SkipDiffs) -> Self {
        let FileDiff { path, status, added, removed, .. } = file;
        let (added, removed) = (*added, *removed);
        let previous = file.previous.as_deref().filter(|old| old != path);
        let unwanted = skip.reason(path, previous);
        let patch = file.patch.as_deref().filter(|patch| !patch.is_empty());
        let missing = match (unwanted, patch) {
            (Some(reason), _) => Some(reason),
            (None, Some(patch)) => {
                let lines = |sign: char| patch.split('\n').filter(|line| line.starts_with(sign)).count() as u64;
                (lines('+') != added || lines('-') != removed).then_some(Reason::TooLarge)
            }
            (None, None) if added + removed > 0 => Some(Reason::TooLarge),
            (None, None) => {
                let end = path.rsplit_once('.').map(|(_, end)| end.to_lowercase()).unwrap_or_default();
                Some(if BINARY.contains(&end.as_str()) { Reason::Binary } else { Reason::NoText })
            }
        };
        Self {
            only_lock: status == "modified" && previous.is_none() && unwanted == Some(Reason::LockFile),
            hunks: patch.filter(|_| unwanted.is_none()).map(|patch| hunks(&masked(patch))).unwrap_or_default(),
            path: masked(path),
            previous: previous.map(masked),
            status: status.clone(),
            added,
            removed,
            missing,
        }
    }

    /// As the step reports it.
    pub fn report(&self, shown: Shown, reason: Option<Reason>) -> Value {
        let mut report = json!({
            "path": self.path, "status": self.status, "added": self.added, "removed": self.removed,
            "diff": shown, "reason": reason,
        });
        if let Some(previous) = &self.previous {
            report["previous_path"] = json!(previous);
        }
        report
    }
}
