//! How big a dependency update a pull request is.
//!
//! Sources, most reliable first: the `update-type:` entries Dependabot writes
//! into the head commit (the largest wins); a Dependabot group the policy maps
//! to a type; the versions in the title. Anything else counts as major, so an
//! unrecognised update is never merged automatically. Below 1.0 the first
//! non-zero component is the major one. Dependabot calls 0.4 to 0.5 minor all
//! the same, so versions in the title or the commit can still raise its type.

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
    LazyLock::new(|| pattern(r"(?i)\b(?:bump|update)\s+\S+(?:\s+requirement)?\s+from\s+(\S+)\s+to\s+(\S+)"));
static VERSIONS: LazyLock<Option<Regex>> = LazyLock::new(|| pattern(r"(?i)\bfrom\s+(\S+)\s+to\s+(\S+)"));
static HASH_SUFFIX: LazyLock<Option<Regex>> = LazyLock::new(|| pattern(r"-[0-9a-f]{6,}$"));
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
    compare_versions(&found[1], &found[2])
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
        ] {
            assert_eq!(detect(title, branch, message, &groups), expected, "{title} {branch}");
        }
    }
}
