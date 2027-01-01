//! How big a dependency update a pull request is.
//!
//! Sources, most reliable first: the `update-type:` entries Dependabot writes
//! into its commit (the largest wins); a Dependabot group the policy maps
//! to a type; the versions in the title. Anything else counts as major, so an
//! unrecognised update is never merged automatically. Below 1.0 the first
//! non-zero component is the major one. Dependabot calls 0.4 to 0.5 minor all
//! the same, so versions in the title or the commit can still raise its type.
//! A minor version of a language is major, too, whatever says that it is minor.

use std::collections::BTreeMap;
use std::sync::LazyLock;

use regex::Regex;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UpdateType {
    Patch,
    Minor,
    Major,
}

impl UpdateType {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Patch => "patch",
            Self::Minor => "minor",
            Self::Major => "major",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_lowercase().as_str() {
            "patch" => Some(Self::Patch),
            "minor" => Some(Self::Minor),
            "major" => Some(Self::Major),
            _ => None,
        }
    }
}

/// Where the type was read from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UpdateSource {
    Metadata,
    Group,
    Title,
    Fallback,
}

// The patterns are literals covered by the tests below; one that did not
// compile would match nothing and leave every update major.
fn pattern(source: &str) -> Option<Regex> {
    Regex::new(source).ok()
}

static METADATA: LazyLock<Option<Regex>> =
    LazyLock::new(|| pattern(r#"(?i)update-type:\s*['"]?version-update:semver-(patch|minor|major)"#));
static GROUP_TITLE: LazyLock<Option<Regex>> = LazyLock::new(|| pattern(r"(?i)\bthe\s+([\w.-]+)\s+group\b"));
static BUMP_TITLE: LazyLock<Option<Regex>> =
    LazyLock::new(|| pattern(r"(?i)\b(?:bump|update)\s+(\S+)(?:\s+requirement)?\s+from\s+(\S+)\s+to\s+(\S+)"));
static VERSIONS: LazyLock<Option<Regex>> = LazyLock::new(|| pattern(r"(?i)\bfrom\s+(\S+)\s+to\s+(\S+)"));
static HASH_SUFFIX: LazyLock<Option<Regex>> = LazyLock::new(|| pattern(r"-[0-9a-f]{6,}$"));
static NAMES: LazyLock<Option<Regex>> = LazyLock::new(|| pattern(r#"(?m)^- dependency-name: ['"]?(.+?)['"]?$"#));
static STEPS: LazyLock<Option<Regex>> =
    LazyLock::new(|| pattern(r"(?m)^(?:Updates|Bumps) (?P<name>\S+) from (?P<old>\S+) to (?P<new>\S+?)\.?$"));
static VERSION: LazyLock<Option<Regex>> = LazyLock::new(|| pattern(r"^v?(\d+(?:\.\d+)*)"));

fn from_commit_message(message: &str) -> Option<UpdateType> {
    METADATA.as_ref()?.captures_iter(message).filter_map(|c| UpdateType::parse(&c[1])).max()
}

fn group_of(branch: &str, title: &str) -> Option<String> {
    if let Some(found) = GROUP_TITLE.as_ref()?.captures(title) {
        return Some(found[1].to_lowercase());
    }
    let last = branch.strip_prefix("dependabot/")?.rsplit('/').next()?;
    let hash = HASH_SUFFIX.as_ref()?.find(last)?;
    Some(last[..hash.start()].to_lowercase())
}

fn version(text: &str) -> Option<Vec<u64>> {
    let text = text.trim().trim_matches(|c| "'\"`,".contains(c));
    VERSION.as_ref()?.captures(text)?[1].split('.').map(|part| part.parse().ok()).collect()
}

/// The semver step between two versions; `None` if either is no version or
/// they are equal.
fn compare_versions(old: &str, new: &str) -> Option<UpdateType> {
    let (mut old, mut new) = (version(old)?, version(new)?);
    let width = old.len().max(new.len()).max(3);
    old.resize(width, 0);
    new.resize(width, 0);
    let first = old.iter().zip(&new).position(|(a, b)| a != b)?;
    let lead = old.iter().zip(&new).position(|(a, b)| *a > 0 || *b > 0)?;
    Some(match first.saturating_sub(lead) {
        0 => UpdateType::Major,
        1 => UpdateType::Minor,
        _ => UpdateType::Patch,
    })
}

fn from_title(title: &str) -> Option<UpdateType> {
    let found = BUMP_TITLE.as_ref()?.captures(title)?;
    compare_versions(&found[2], &found[3])
}

/// Whether the text names a breaking step from a version below 1.0.
fn breaks_below_one(text: &str) -> bool {
    let steps = VERSIONS.as_ref().into_iter().flat_map(|versions| versions.captures_iter(text));
    let below_one = |old: &str| version(old).is_some_and(|parts| parts[0] == 0);
    steps.into_iter().any(|step| below_one(&step[1]) && compare_versions(&step[1], &step[2]) == Some(UpdateType::Major))
}

/// The update type of a pull request; major when unsure.
pub fn detect(
    title: &str,
    branch: &str,
    commit_message: &str,
    groups: &BTreeMap<String, UpdateType>,
) -> (UpdateType, UpdateSource) {
    let (size, source) = read(title, branch, commit_message, groups);
    let in_title = BUMP_TITLE.as_ref().and_then(|bump| bump.captures(title)?.get(1)).map(|name| name.as_str());
    let is_language = || all_names(commit_message).into_iter().chain(in_title).any(is_runtime);
    (if size == UpdateType::Minor && is_language() { UpdateType::Major } else { size }, source)
}

/// [`detect`] by what the sources say about versions alone.
fn read(
    title: &str,
    branch: &str,
    commit_message: &str,
    groups: &BTreeMap<String, UpdateType>,
) -> (UpdateType, UpdateSource) {
    if let Some(found) = from_commit_message(commit_message) {
        let breaking = breaks_below_one(title) || breaks_below_one(commit_message);
        return (if breaking { UpdateType::Major } else { found }, UpdateSource::Metadata);
    }
    if let Some(found) = group_of(branch, title).and_then(|group| groups.get(&group)) {
        return (*found, UpdateSource::Group);
    }
    match from_title(title) {
        Some(found) => (found, UpdateSource::Title),
        None => (UpdateType::Major, UpdateSource::Fallback),
    }
}

/// Their minor versions break packages that have no build for them yet, which
/// CI does not always see.
const RUNTIMES: [&str; 8] = ["python", "node", "golang", "ruby", "php", "rust", "openjdk", "eclipse-temurin"];

/// Whether `name` is a language, wherever its image comes from. A package of npm
/// with a scope, such as `@types/node`, is none.
fn is_runtime(name: &str) -> bool {
    !name.starts_with('@') && name.rsplit('/').next().is_some_and(|name| RUNTIMES.contains(&name))
}

/// Every dependency a commit of Dependabot names, in the block at its end or
/// where it shows the versions: one of them may be incomplete.
pub(super) fn all_names(message: &str) -> Vec<&str> {
    let steps = STEPS.as_ref().into_iter().flat_map(|steps| steps.captures_iter(message));
    // `x`, or [x](address)
    let shown = steps.filter_map(|step| step.name("name")).map(|name| {
        let name = name.as_str().trim_matches('`');
        name.strip_prefix('[').and_then(|name| name.split(']').next()).unwrap_or(name).trim_matches('`')
    });
    names_in(message).into_iter().chain(shown).collect()
}

fn names_in(message: &str) -> Vec<&str> {
    let names = NAMES.as_ref().into_iter().flat_map(|names| names.captures_iter(message));
    names.filter_map(|found| found.get(1)).map(|name| name.as_str()).collect()
}

/// The biggest update in a commit of Dependabot, stricter than [`detect`]:
/// major as well when the message does not show the versions of every
/// dependency.
pub(super) fn of_dependabot(message: &str) -> UpdateType {
    let (Some(steps), Some(metadata)) = (STEPS.as_ref(), METADATA.as_ref()) else {
        return UpdateType::Major;
    };
    let names = names_in(message);
    let steps: Vec<_> = steps.captures_iter(message).collect();
    let declared: Vec<_> = metadata.captures_iter(message).filter_map(|c| UpdateType::parse(&c[1])).collect();
    if names.is_empty() || steps.len() < names.len() {
        return UpdateType::Major;
    }
    let all_declared = declared.len() >= names.len();
    let by_versions = steps.iter().filter(|step| !all_declared || version(&step["old"]).is_none_or(|old| old[0] == 0));
    let by_versions = by_versions.map(|step| compare_versions(&step["old"], &step["new"]).unwrap_or(UpdateType::Major));
    let size = declared.iter().copied().chain(by_versions).max().unwrap_or(UpdateType::Major);
    if size == UpdateType::Minor && names.into_iter().any(is_runtime) {
        return UpdateType::Major;
    }
    size
}

#[cfg(test)]
mod tests {
    use super::*;
    use UpdateSource as S;
    use UpdateType::{Major, Minor, Patch};

    #[test]
    fn detects_from_the_most_reliable_source() {
        let metadata =
            "Bump x\n\nupdated-dependencies:\n- dependency-name: a\n  update-type: version-update:semver-patch\n\
                        - dependency-name: b\n  update-type: 'version-update:semver-minor'\n";
        let zero = "Bumps the all group with 2 updates.\n\nUpdates `a` from 1.2.0 to 1.3.0\n\
                    Updates `b` from 0.27.0 to 0.29.1\n\n  update-type: version-update:semver-minor\n";
        let groups = BTreeMap::from([("minor-and-patch".to_owned(), Minor)]);
        let language = "Updates `python` from 3.11 to 3.15\n\n- dependency-name: python\n";
        let language_metadata = format!("{language}  update-type: version-update:semver-minor\n");
        for (title, branch, message, expected) in [
            ("Bump x from 1.0.0 to 2.0.0", "", metadata, (Minor, S::Metadata)),
            ("Bump the all group with 2 updates", "", zero, (Major, S::Metadata)),
            ("Bump x from 0.27.0 to 0.29.1", "", metadata, (Major, S::Metadata)),
            ("Bump x from 0.27.0 to 0.27.1", "", metadata, (Minor, S::Metadata)),
            ("Bump the minor-and-patch group with 3 updates", "", "", (Minor, S::Group)),
            ("Weekly", "dependabot/pip/minor-and-patch-0a1b2c3d4e", "", (Minor, S::Group)),
            ("Weekly", "feature/minor-and-patch-0a1b2c3d4e", "", (Major, S::Fallback)),
            ("Bump the other group", "", "", (Major, S::Fallback)),
            ("Bump x from 1.2.3 to 1.2.4", "", "", (Patch, S::Title)),
            ("Bump x from v1.2 to v1.3", "", "", (Minor, S::Title)),
            ("Update x requirement from 1.2.3 to 2.0", "", "", (Major, S::Title)),
            ("Bump x from 0.4 to 0.5", "", "", (Major, S::Title)),
            ("Bump x from 0.4.1 to 0.4.2", "", "", (Minor, S::Title)),
            ("Bump x from 0.0.1 to 0.0.2", "", "", (Major, S::Title)),
            ("Bump x from abc to def", "", "", (Major, S::Fallback)),
            ("Fix a bug", "", "", (Major, S::Fallback)),
            ("Bump python from 3.11-slim to 3.15-slim", "", "", (Major, S::Title)),
            ("Bump library/python from 3.15.0 to 3.15.1", "", "", (Patch, S::Title)),
            ("Bump @types/node from 24.1.0 to 24.2.0", "", "", (Minor, S::Title)),
            ("Bump python-dateutil from 2.8.0 to 2.9.0", "", "", (Minor, S::Title)),
            ("Bump the minor-and-patch group", "", language, (Major, S::Group)),
            ("Bump the images group", "", &language_metadata, (Major, S::Metadata)),
        ] {
            assert_eq!(detect(title, branch, message, &groups), expected, "{title} {branch}");
        }
    }

    fn message(updates: &[(&str, &str, &str, &str)]) -> String {
        let steps = updates.iter().map(|(name, old, new, _)| format!("Updates `{name}` from {old} to {new}\n"));
        let entries = updates.iter().map(|(name, _, _, size)| {
            let size =
                if size.is_empty() { String::new() } else { format!("  update-type: version-update:semver-{size}\n") };
            format!("- dependency-name: {name}\n{size}")
        });
        steps.chain(entries).collect()
    }

    #[test]
    fn a_name_counts_wherever_the_commit_shows_it() {
        let cut = "Updates `postgres` from 17.1 to 17.2\nBumps [@a/b](https://x/y) from 1.0.0 to 1.0.1.\n\
                   - dependency-name: x\n  update-type: version-update:semver-patch";
        assert_eq!(all_names(cut), ["x", "postgres", "@a/b"]);
    }

    #[test]
    fn a_commit_of_dependabot_has_to_show_every_step() {
        for (updates, expected) in [
            (&[("x", "1.2.3", "1.2.4", "patch")][..], Patch),
            (&[("x", "1.2.3", "1.2.4", "patch"), ("y", "1.2", "1.3", "minor")], Minor),
            (&[("x", "1.2.3", "1.2.4", "patch"), ("y", "1.2", "2.0", "major")], Major),
            (&[("x", "0.348.0", "0.350.0", "minor")], Major),
            (&[("x", "0.27.0", "0.27.1", "patch")], Minor),
            (&[("x", "3.14-slim", "3.15-slim", "")], Minor),
            (&[("x", "3.14-slim", "4.0-slim", "")], Major),
            (&[("x", "abc", "def", "")], Major),
            (&[("python", "3.14.2", "3.15-slim", "minor")], Major),
            (&[("library/node", "3.14.2", "3.15", "minor")], Major),
            (&[("python", "3.14.2", "3.14.3-slim", "patch")], Patch),
            (&[("python-dateutil", "3.14.2", "3.15.0", "minor")], Minor),
            (&[("@types/node", "24.1.0", "24.2.0", "minor")], Minor),
        ] {
            assert_eq!(of_dependabot(&message(updates)), expected, "{updates:?}");
        }
        let one = "Bumps [zipp](https://x) from 3.23.0 to 3.24.0.\n- dependency-name: zipp\n  \
                   update-type: version-update:semver-minor";
        assert_eq!(of_dependabot(one), Minor);
        assert_eq!(of_dependabot("Bumps the group with 2 updates."), Major);
        // One of two versions is missing: it could be a breaking 0.x one.
        let hidden = one.to_owned() + "\n- dependency-name: other\n  update-type: version-update:semver-minor";
        assert_eq!(of_dependabot(&hidden), Major);
    }
}
