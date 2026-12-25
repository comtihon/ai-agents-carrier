//! The files a repository needs for automatic updates.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;

use carrier_core::{json, Object};
use carrier_workflow::packs::setups::ProposedFile;

use crate::github::forks::BRANCH;
use crate::github::sync::Tree;

/// What is merged once carrier approved it.
#[derive(Debug, Clone, Copy)]
pub(super) enum Merging<'a> {
    /// Pull requests of Dependabot into the default branch.
    Updates,
    /// Those that bring this branch of a fork up to date.
    Fork(&'a str),
}

impl Merging<'_> {
    fn path(self) -> &'static str {
        match self {
            Self::Updates => MERGE,
            Self::Fork(_) => FORK_MERGE,
        }
    }
}

pub(super) const DEPENDABOT: &str = ".github/dependabot.yml";
const DEPENDABOT_NAMES: [&str; 2] = [DEPENDABOT, ".github/dependabot.yaml"];
pub(super) const WORKFLOWS: &str = ".github/workflows/";
const MERGE: &str = ".github/workflows/dependabot-merge.yml";
const FORK_MERGE: &str = ".github/workflows/carrier-fork-merge.yml";
const APPROVED: &str = ".github/workflows/carrier-approved.yml";
const MERGE_TEXT: &str = include_str!("../../../packs/github/repository/dependabot-merge.yml");
const APPROVED_TEXT: &str = include_str!("../../../packs/github/repository/carrier-approved.yml");

const FORK_HEADER: &str = "\
# Fork update merge: merges what carrier approved
#
# carrier keeps this fork up to date with the repository it comes from. It never
# writes to this branch itself: it opens a pull request, and when everything in
# it is merged and validated, it adds the label `carrier-approved`. This merges
# such a pull request when
# - carrier's own App opened it from a branch of its own in this repository;
# - carrier's App added the label, last, and after the head commit was made;
# - no label says that carrier is still at work or that a person is needed;
# - the latest run of CI_WORKFLOW for exactly this head succeeded.
#
# The job has a token that can write and never checks out or runs anything of
# the pull request. Keep it that way. GitHub switches Actions off in new forks:
# switch them on under \"Actions\", or merge by hand.
";

/// File that shows a package manager → Dependabot's name for it. Of several in
/// one directory for the same kind of package, the first counts.
const MANIFESTS: [(&str, &str); 14] = [
    ("package.json", "npm"),
    ("Cargo.toml", "cargo"),
    ("uv.lock", "uv"),
    ("requirements.txt", "pip"),
    ("pyproject.toml", "pip"),
    ("go.mod", "gomod"),
    ("Dockerfile", "docker"),
    ("Gemfile", "bundler"),
    ("composer.json", "composer"),
    ("pom.xml", "maven"),
    ("build.gradle", "gradle"),
    ("build.gradle.kts", "gradle"),
    ("pubspec.yaml", "pub"),
    ("mix.exs", "mix"),
];
/// Directories below the root that are looked at.
const DEPTH: usize = 3;
const MAX_DIRECTORIES: usize = 20;

/// The default branch of a repository, as far as setups care.
pub(super) struct Snapshot {
    pub branch: String,
    pub commit: String,
    /// Id of its tree.
    pub tree: String,
    pub files: Tree,
    pub private: bool,
}

/// The workflow whose success the merge waits for, or what to ask.
pub(super) fn ci_workflow(files: &Tree, options: &Object) -> Result<String, String> {
    let ours = [MERGE, FORK_MERGE, APPROVED];
    let names: Vec<&str> = files
        .keys()
        .filter(|path| !ours.contains(&path.as_str()))
        .filter_map(|path| path.strip_prefix(WORKFLOWS))
        .filter(|name| !name.contains('/') && (name.ends_with(".yml") || name.ends_with(".yaml")))
        .collect();
    let listed = if names.is_empty() { "there are none".to_owned() } else { names.join(", ") };
    if let Some(asked) =
        options.get("ci_workflow").and_then(|name| name.as_str()).map(str::trim).filter(|n| !n.is_empty())
    {
        let found = names.iter().find(|name| **name == asked);
        return found.map(|name| (*name).to_owned()).ok_or_else(|| {
            format!("there is no workflow '{asked}' (option ci_workflow). Workflows of the repository: {listed}.")
        });
    }
    match names[..] {
        [only] => Ok(only.to_owned()),
        _ if names.contains(&"ci.yml") => Ok("ci.yml".to_owned()),
        _ => Err(format!(
            "Say which workflow has to succeed before an update is merged (option ci_workflow). Workflows of the \
             repository: {listed}."
        )),
    }
}

/// The merge workflow and the one that starts it, without those that are there.
pub(super) fn merge_files(at: &Snapshot, merging: Merging<'_>, bot: &str, ci: &str) -> Vec<ProposedFile> {
    let (text, base) = match merging {
        Merging::Updates => (MERGE_TEXT.to_owned(), at.branch.as_str()),
        Merging::Fork(target) => (fork_merge(bot), target),
    };
    // JSON strings are YAML strings: no name can break out of its value.
    let mut text = text
        .replace("CARRIER_BOT: acme-carrier[bot]", &format!("CARRIER_BOT: {}", json!(bot)))
        .replace("CI_WORKFLOW: ci.yml", &format!("CI_WORKFLOW: {}", json!(ci)))
        .replace("BASE: main", &format!("BASE: {}", json!(base)));
    if at.private {
        // Its minutes are paid for.
        text = text.replace(r#"- cron: "*/10 * * * *" # private repository: "17 * * * *""#, r#"- cron: "17 * * * *""#);
    }
    let files = [(merging.path(), text), (APPROVED, APPROVED_TEXT.to_owned())];
    let missing = files.into_iter().filter(|(path, _)| !at.files.contains_key(*path));
    missing.map(|(path, content)| ProposedFile { path: path.to_owned(), content }).collect()
}

/// The merge workflow for the pull requests `bot` opens in a fork: the same
/// checks, another author and only its own branches.
fn fork_merge(bot: &str) -> String {
    let body = MERGE_TEXT.split_once("\nname: ").map_or(MERGE_TEXT, |(_, body)| body);
    let body = body
        .replacen("Dependabot merge", "Fork update merge", 1)
        .replace("AUTHOR: dependabot[bot]", &format!("AUTHOR: {}", json!(bot)))
        .replace("HEADS: \"\"", &format!("HEADS: {}", json!(BRANCH)))
        // In a condition of GitHub, where a quote is written twice.
        .replace("'dependabot[bot]'", &format!("'{}'", bot.replace('\'', "''")));
    format!("{FORK_HEADER}name: {body}")
}

pub(super) fn has_merge_files(files: &Tree, merging: Merging<'_>) -> bool {
    [merging.path(), APPROVED].iter().all(|path| files.contains_key(*path))
}

/// `dependabot.yml` for the package managers `files` show; `None` when it is
/// there or nothing is found to update.
pub(super) fn dependabot(files: &Tree) -> Option<ProposedFile> {
    if has_dependabot(files) {
        return None;
    }
    let mut found: BTreeMap<&str, BTreeSet<String>> = BTreeMap::new();
    for path in files.keys() {
        let (directory, name) = path.rsplit_once('/').unwrap_or(("", path));
        let hidden =
            directory.split('/').any(|part| part.starts_with('.') || part == "node_modules" || part == "vendor");
        if (hidden && !directory.is_empty()) || directory.split('/').count() > DEPTH {
            continue;
        }
        let Some((_, ecosystem)) = MANIFESTS.iter().find(|(manifest, _)| *manifest == name) else { continue };
        let has_uv = || files.contains_key(&path.replace("pyproject.toml", "uv.lock"));
        if name == "pyproject.toml" && has_uv() {
            continue;
        }
        found.entry(ecosystem).or_default().insert(format!("/{directory}"));
    }
    let actions = files.keys().any(|path| path.starts_with(WORKFLOWS));
    if found.is_empty() && !actions {
        return None;
    }
    let mut text = String::from(
        "# Updates that carrier validates and approves. Small updates come together,\n\
         # because every merge puts the other pull requests out of date.\n\
         version: 2\nupdates:\n",
    );
    let schedule = "    schedule: {interval: weekly}\n    groups:\n";
    if actions {
        let _ = write!(
            text,
            "  - package-ecosystem: github-actions\n    directory: /\n{schedule}      actions:\n        patterns: [\"*\"]\n"
        );
    }
    for (ecosystem, directories) in found {
        let directories: Vec<String> = directories.into_iter().take(MAX_DIRECTORIES).collect();
        let place = match &directories[..] {
            [only] => format!("directory: {}", json!(only)),
            several => format!("directories: {}", json!(several)),
        };
        let _ = write!(
            text,
            "  - package-ecosystem: {ecosystem}\n    {place}\n{schedule}      minor-and-patch:\n        \
             update-types: [minor, patch]\n"
        );
    }
    Some(ProposedFile { path: DEPENDABOT.to_owned(), content: text })
}

pub(super) fn has_dependabot(files: &Tree) -> bool {
    DEPENDABOT_NAMES.iter().any(|path| files.contains_key(*path))
}
