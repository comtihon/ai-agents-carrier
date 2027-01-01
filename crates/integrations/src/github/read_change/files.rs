//! The changed files of a pull request, and which diffs a reviewer does not
//! need. In doubt a diff is shown: what is left out nobody looks at.

use carrier_core::{json, Value};
use carrier_net::mask::masker;
use serde::Serialize;

use crate::github::sync;
use crate::shared::json::text;

/// Besides the ones [`sync::is_lock_file`] knows.
const LOCK_FILES: [&str; 12] = [
    "bun.lockb",
    "deno.lock",
    "flake.lock",
    "mix.lock",
    "pubspec.lock",
    "packages.lock.json",
    "gradle.lockfile",
    "go.work.sum",
    "Chart.lock",
    "Package.resolved",
    "Cartfile.resolved",
    ".terraform.lock.hcl",
];
const GENERATED: [&str; 17] = [
    ".min.js",
    ".min.mjs",
    ".min.css",
    ".js.map",
    ".mjs.map",
    ".css.map",
    ".pb.go",
    ".pb.gw.go",
    ".pb.cc",
    ".pb.h",
    "_pb2.py",
    "_pb2.pyi",
    "_pb2_grpc.py",
    ".g.dart",
    ".freezed.dart",
    ".g.cs",
    ".designer.cs",
];
/// Only for files GitHub shows no text of.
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
    Binary,
    /// Nothing GitHub shows: binary, empty, moved, another mode.
    NoText,
    /// For GitHub.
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
            Self::Binary => "binary file",
            Self::NoText => "no changed text: binary, empty, moved or another mode",
            Self::TooLarge => "too large for GitHub to show",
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
    /// Nothing but versions a resolver wrote down changed.
    pub only_lock: bool,
}

fn is_lock_file(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or_default();
    sync::is_lock_file(name) || LOCK_FILES.contains(&name)
}

/// `vendor` is also what a shop calls its suppliers, so below the root it
/// counts only as Go fills it: `vendor/example.com/…`.
fn is_vendored(path: &str) -> bool {
    let parts: Vec<&str> = path.split('/').collect();
    let folders = &parts[..parts.len() - 1];
    matches!(folders.first(), Some(&("vendor" | "third_party" | "third-party")))
        || folders.iter().any(|folder| matches!(*folder, "node_modules" | "bower_components"))
        || folders.windows(2).any(|pair| pair[0] == "vendor" && pair[1].contains('.'))
}

fn is_generated(path: &str) -> bool {
    let lower = path.to_lowercase();
    let name = lower.rsplit('/').next().unwrap_or_default();
    GENERATED.iter().any(|end| name.ends_with(end))
        || name.contains(".generated.")
        || lower.split('/').any(|folder| folder == "__generated__")
}

/// By its path alone: what a file says about itself is the author's word.
fn unwanted(path: &str) -> Option<Reason> {
    if is_lock_file(path) {
        Some(Reason::LockFile)
    } else if is_vendored(path) {
        Some(Reason::Vendored)
    } else {
        is_generated(path).then_some(Reason::Generated)
    }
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
    /// From GitHub's entry for it.
    pub fn of(file: &Value) -> Self {
        let path = text(&file["filename"]);
        let previous = file["previous_filename"].as_str().filter(|old| *old != path);
        let status = text(&file["status"]);
        let count = |field: &str| file[field].as_u64().unwrap_or_default();
        let (added, removed) = (count("additions"), count("deletions"));
        // Code that moves to where nobody looks is code.
        let unwanted = unwanted(&path).filter(|_| previous.is_none_or(|old| self::unwanted(old).is_some()));
        let patch = file["patch"].as_str().filter(|patch| !patch.is_empty());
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
            only_lock: status == "modified" && previous.is_none() && is_lock_file(&path),
            hunks: patch.filter(|_| unwanted.is_none()).map(|patch| hunks(&masked(patch))).unwrap_or_default(),
            path: masked(&path),
            previous: previous.map(masked),
            status,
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
