//! Which diffs a reviewer does not need. In doubt a diff is shown: what is
//! left out nobody looks at.

use carrier_core::ports::glob_match;
use carrier_core::{Error, Result};
use serde::Deserialize;

use super::files::Reason;

const LOCK_FILES: [&str; 26] = [
    "Cargo.lock",
    "uv.lock",
    "package-lock.json",
    "yarn.lock",
    "pnpm-lock.yaml",
    "poetry.lock",
    "npm-shrinkwrap.json",
    "bun.lock",
    "bun.lockb",
    "Gemfile.lock",
    "composer.lock",
    "go.sum",
    "go.work.sum",
    "Pipfile.lock",
    "pdm.lock",
    "Podfile.lock",
    "deno.lock",
    "flake.lock",
    "mix.lock",
    "pubspec.lock",
    "packages.lock.json",
    "gradle.lockfile",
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

/// What a workflow changes about it: globs of whole paths, where `*` also
/// matches `/`. `remove` wins.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SkipDiffs {
    #[serde(default)]
    add: Vec<String>,
    #[serde(default)]
    remove: Vec<String>,
}

pub(super) fn is_lock_file(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or_default();
    LOCK_FILES.contains(&name)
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
fn built_in(path: &str) -> Option<Reason> {
    if is_lock_file(path) {
        Some(Reason::LockFile)
    } else if is_vendored(path) {
        Some(Reason::Vendored)
    } else {
        is_generated(path).then_some(Reason::Generated)
    }
}

impl SkipDiffs {
    /// Refuse templates: a text from a change must not decide what reviewers
    /// do not see.
    pub fn check(&self) -> Result<()> {
        let is_wrong = |glob: &&String| glob.trim().is_empty() || glob.contains(['{', '}']);
        match self.add.iter().chain(&self.remove).find(is_wrong) {
            Some(glob) => Err(Error::Invalid(format!("skip_diffs takes fixed globs of files, not '{glob}'"))),
            None => Ok(()),
        }
    }

    fn of_path(&self, path: &str) -> Option<Reason> {
        let is_in = |globs: &[String]| globs.iter().any(|glob| glob_match(glob.trim(), path));
        if is_in(&self.remove) {
            return None;
        }
        built_in(path).or_else(|| is_in(&self.add).then_some(Reason::Configured))
    }

    /// Why nobody needs the diff of `path`, which was at `previous` before.
    pub fn reason(&self, path: &str, previous: Option<&str>) -> Option<Reason> {
        // Code that moves to where nobody looks is code.
        self.of_path(path).filter(|_| previous.is_none_or(|old| self.of_path(old).is_some()))
    }
}
