//! The files a repository needs for automatic updates.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;

use carrier_core::{json, Object, Value};
use carrier_workflow::packs::setups::ProposedFile;

use crate::github::base;
use crate::github::forks::BRANCH;
use crate::github::sync::Tree;
use crate::shared::json::{items, text};

/// What is merged once carrier approved it.
#[derive(Debug, Clone, Copy)]
pub(super) enum Merging<'a> {
    /// Pull requests of Dependabot into the default branch, and carrier's
    /// repairs of that branch if `base_fixes`.
    Updates { base_fixes: bool },
    /// Those that bring this branch of a fork up to date, and nothing else.
    Fork(&'a str),
}

impl Merging<'_> {
    pub(super) fn path(self) -> &'static str {
        match self {
            Self::Updates { .. } => MERGE,
            Self::Fork(_) => FORK_MERGE,
        }
    }

    pub(super) fn takes_base_fixes(self) -> bool {
        matches!(self, Self::Updates { base_fixes: true })
    }
}

pub(super) const DEPENDABOT: &str = ".github/dependabot.yml";
const DEPENDABOT_NAMES: [&str; 2] = [DEPENDABOT, ".github/dependabot.yaml"];
pub(super) const WORKFLOWS: &str = ".github/workflows/";
pub(super) const MERGE: &str = ".github/workflows/dependabot-merge.yml";
pub(super) const FORK_MERGE: &str = ".github/workflows/carrier-fork-merge.yml";
pub(super) const APPROVED: &str = ".github/workflows/carrier-approved.yml";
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
# - carrier's App added the label, last;
# - a comment of carrier's App, which nobody edited, says that exactly this head
#   was validated for exactly this branch;
# - no label says that carrier is still at work or that a person is needed;
# - the latest run of CI_WORKFLOW for exactly this head, in this repository,
#   succeeded.
#
# The job has a token that can write and never checks out or runs anything of
# the pull request. Keep it that way.
#
# GitHub switches Actions off in new forks, and scheduled workflows even where
# Actions are on: enable both under \"Actions\", or merge by hand.
#
# A merge made with GITHUB_TOKEN starts no workflow, also none that runs on a
# push to this branch, such as a build or a deployment. AFTER_MERGE names one
# that is started after each merge. It needs the trigger `workflow_dispatch`,
# and this job `actions: write`.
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

/// A branch of a repository, as far as setups care.
pub(super) struct Snapshot {
    pub branch: String,
    pub commit: String,
    /// Id of its tree.
    pub tree: String,
    pub files: Tree,
    pub private: bool,
}

/// Workflows of the repository's own.
fn own_workflows(files: &Tree) -> Vec<&str> {
    let ours = [MERGE, FORK_MERGE, APPROVED];
    files
        .keys()
        .filter(|path| !ours.contains(&path.as_str()))
        .filter_map(|path| path.strip_prefix(WORKFLOWS))
        .filter(|name| !name.contains('/') && (name.ends_with(".yml") || name.ends_with(".yaml")))
        .collect()
}

fn listed(names: &[&str]) -> String {
    if names.is_empty() {
        "there are none".to_owned()
    } else {
        names.join(", ")
    }
}

/// An option of setups.yaml that texts for people mention.
pub(super) struct Asked {
    pub key: &'static str,
    /// As the form shows it.
    pub name: &'static str,
}

pub(super) const CI: Asked = Asked { key: "ci_workflow", name: "Workflow that has to succeed" };
pub(super) const AFTER_MERGE: Asked = Asked { key: "after_merge_workflow", name: "Workflow to start after a merge" };
pub(super) const FORKS: Asked = Asked { key: "forks", name: "Listed forks" };

/// The workflow that `option` names; `None`: nobody answered it.
fn named(files: &Tree, options: &Object, option: &Asked) -> Result<Option<String>, String> {
    let asked = options.get(option.key).and_then(|name| name.as_str()).map(str::trim).filter(|name| !name.is_empty());
    let Some(asked) = asked else { return Ok(None) };
    let names = own_workflows(files);
    if names.contains(&asked) {
        return Ok(Some(asked.to_owned()));
    }
    Err(format!(
        "\"{}\": there is no workflow '{asked}'. Workflows of the repository: {}.",
        option.name,
        listed(&names)
    ))
}

/// The workflow whose success the merge waits for, or what to ask.
pub(super) fn ci_workflow(files: &Tree, options: &Object) -> Result<String, String> {
    if let Some(asked) = named(files, options, &CI)? {
        return Ok(asked);
    }
    let names = own_workflows(files);
    match names[..] {
        [only] => Ok(only.to_owned()),
        _ if names.contains(&"ci.yml") => Ok("ci.yml".to_owned()),
        _ => Err(format!(
            "Say under \"{}\" which one an update waits for before it is merged. Workflows of the repository: {}.",
            CI.name,
            listed(&names)
        )),
    }
}

/// Whether the merge workflow is to take carrier's repairs of the base branch,
/// too (option merge_base_fixes).
pub(super) fn merges_base_fixes(options: &Object) -> bool {
    options.get("merge_base_fixes").is_some_and(|value| *value == "yes")
}

/// The line of the merge workflow that does it.
pub(super) fn base_fixes_line() -> String {
    format!("BASE_FIXES: {}", json!(base::BRANCH))
}

/// The workflow to start after a merge, if somebody named one.
pub(super) fn after_merge_workflow(files: &Tree, options: &Object) -> Result<Option<String>, String> {
    named(files, options, &AFTER_MERGE)
}

/// What a merge waits for, and what waits for it.
pub(super) struct Waits {
    pub ci: String,
    /// Started after each merge.
    pub after: Option<String>,
}

/// A merge workflow of an earlier version, which takes the label for an
/// approval of whatever is there now.
pub(super) struct OldMerge(Value);

impl OldMerge {
    /// `None`: the file asks for the record, or somebody wrote it themselves.
    pub fn of(text: &str) -> Option<Self> {
        if !text.contains("CARRIER_BOT:") || !text.contains("waits_for()") || text.contains("carrier:approved ") {
            return None;
        }
        let file: Value = serde_norway::from_str(text).unwrap_or_default();
        let jobs = file["jobs"].as_object().into_iter().flat_map(|jobs| jobs.values());
        let mut steps = jobs.flat_map(|job| items(&job["steps"]));
        let env = steps.find_map(|step| step["env"].get("CARRIER_BOT").map(|_| step["env"].clone()));
        Some(Self(env.unwrap_or_default()))
    }

    fn setting(&self, name: &str) -> Option<String> {
        Some(text(&self.0[name]).trim().to_owned()).filter(|value| !value.is_empty())
    }

    /// Where it merges to.
    pub fn base(&self) -> Option<String> {
        self.setting("BASE")
    }

    /// Whether it merges repairs of the base branch.
    pub fn merges_base_fixes(&self) -> bool {
        self.setting("BASE_FIXES").is_some()
    }

    /// `options`, and what the file says where they say nothing.
    pub fn complete(&self, options: &Object) -> Object {
        let kept = [(CI.key, self.setting("CI_WORKFLOW")), (AFTER_MERGE.key, self.setting("AFTER_MERGE"))];
        let mut options = options.clone();
        for (key, value) in kept {
            let is_open = options.get(key).is_none_or(|given| text(given).trim().is_empty());
            if let Some(value) = value.filter(|_| is_open) {
                options.insert(key.to_owned(), value.into());
            }
        }
        options
    }
}

/// The file that tells the merge workflow about an approval. GitHub takes it
/// from the branch a pull request goes into.
pub(super) fn approved_file(files: &Tree) -> Option<ProposedFile> {
    let is_missing = !files.contains_key(APPROVED);
    is_missing.then(|| ProposedFile { path: APPROVED.to_owned(), content: APPROVED_TEXT.to_owned() })
}

/// The merge workflow and the one that starts it, without those that are there
/// unless `old` is to be replaced.
pub(super) fn merge_files(
    at: &Snapshot,
    merging: Merging<'_>,
    bot: &str,
    waits: &Waits,
    old: Option<&OldMerge>,
) -> Vec<ProposedFile> {
    let kept = old.and_then(OldMerge::base);
    let (text, base) = match merging {
        Merging::Updates { .. } => (MERGE_TEXT.to_owned(), kept.as_deref().unwrap_or(&at.branch)),
        Merging::Fork(target) => (fork_merge(bot), target),
    };
    // JSON strings are YAML strings: no name can break out of its value.
    let mut text = text
        .replace("CARRIER_BOT: acme-carrier[bot]", &format!("CARRIER_BOT: {}", json!(bot)))
        .replace("CI_WORKFLOW: ci.yml", &format!("CI_WORKFLOW: {}", json!(waits.ci)))
        .replace("BASE: main", &format!("BASE: {}", json!(base)));
    if merging.takes_base_fixes() {
        text = text.replace(r#"BASE_FIXES: """#, &base_fixes_line());
    }
    if let Some(after) = &waits.after {
        text = text
            .replace("AFTER_MERGE: \"\"", &format!("AFTER_MERGE: {}", json!(after)))
            .replace("actions: read # write, if AFTER_MERGE is set", "actions: write");
    }
    if at.private {
        // Its minutes are paid for.
        text = text.replace(r#"- cron: "*/10 * * * *" # private repository: "17 * * * *""#, r#"- cron: "17 * * * *""#);
    }
    let is_wanted = old.is_some() || !at.files.contains_key(merging.path());
    let merge = is_wanted.then(|| ProposedFile { path: merging.path().to_owned(), content: text });
    merge.into_iter().chain(approved_file(&at.files)).collect()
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
