//! Whether a pull request changes code or only versions.
//!
//! Decided from the changed files alone, never by an agent, and in doubt it is
//! code: that costs one more look for bugs. "No code" is: every changed file is
//! modified in place and is of a kind listed in [`Kind`], and each changed line
//! is the line it replaces with a higher version. A lock file says little by
//! itself, so it is no code only next to a manifest that changed. Whose pull
//! request it is does not matter, since others can push to Dependabot's, too.
//!
//! What remains: a patch shows three lines around a change. A line like
//! `image: a:1.0` deep inside a YAML block of text is taken for an image when
//! none of them looks like a script. And nobody compares what a lock file or
//! the hash of an action stands for with the version next to it.

use std::cmp::Ordering;
use std::sync::LazyLock;

use carrier_core::Value;
use regex::{Captures, Regex};

use super::api::{Installation, Repo};
use super::sync::is_lock_file;
use crate::shared::http::ApiResult;
use crate::shared::json::{items, text};

const PAGE: usize = 100;
/// More files are not looked at: they count as code.
const MAX_FILES: usize = 300;

/// `count`: how many files the pull request says it changes.
pub(super) async fn changes_code(
    client: &Installation,
    repo: &Repo,
    number: u64,
    count: Option<u64>,
) -> ApiResult<bool> {
    let Some(count) =
        count.and_then(|count| usize::try_from(count).ok()).filter(|count| (1..=MAX_FILES).contains(count))
    else {
        return Ok(true);
    };
    let (mut seen, mut locks, mut manifests) = (0, false, false);
    for page in 1..=count.div_ceil(PAGE) {
        let path = format!("/repos/{}/pulls/{number}/files?per_page={PAGE}&page={page}", repo.as_str());
        let listed = client.get(&path, "listing the files of the pull request").await?;
        let files = items(&listed);
        if files.iter().any(is_code) {
            return Ok(true);
        }
        for name in files.iter().map(file_name) {
            locks |= is_lock_file(&name);
            manifests |= Kind::of(&name).is_some_and(Kind::is_manifest);
        }
        seen += files.len();
    }
    Ok(seen != count || (locks && !manifests))
}

fn file_name(file: &Value) -> String {
    let path = text(&file["filename"]);
    path.rsplit('/').next().unwrap_or_default().to_owned()
}

/// Whether this file alone makes it code.
fn is_code(file: &Value) -> bool {
    if file["status"] != "modified" {
        return true;
    }
    let name = file_name(file);
    if is_lock_file(&name) {
        return false;
    }
    let (Some(kind), Some(patch)) = (Kind::of(&name), file["patch"].as_str()) else { return true };
    let lines = |field: &str| file[field].as_u64().and_then(|count| usize::try_from(count).ok());
    !only_versions(kind, patch, lines("additions"), lines("deletions"))
}

/// Files that name versions, by where in a line a version can be.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// `package.json`: a whole line `"name": "^1.2.3",`.
    Json,
    /// `requirements.txt`: after a comparison.
    Requirements,
    /// `pyproject.toml`, `Cargo.toml`: in quotes.
    Toml,
    GoMod,
    /// NuGet: `Version="1.2.3"` or `<…Version>1.2.3<`.
    Xml,
    /// Nothing but versions, such as `.nvmrc`.
    Plain,
    Dockerfile,
    /// Workflows, `cloudbuild.yaml`, Helm values: image tags, actions and keys
    /// called like a version.
    Yaml,
}

/// A version, and what may mark it as a pre-release. Another variant of an
/// image (`-alpine`) is no other version.
const VERSION: &str = r"v?\d+(?:\.\d+)*(?:[-.]?(?:alpha|beta|rc|dev|post|pre|preview|canary)[-.]?\d*(?:\.\d+)*)?";
/// Where a bare number could be a port or a setting.
const DOTTED: &str = r"v?\d+(?:\.\d+)+(?:[-.]?(?:alpha|beta|rc|dev|post|pre|preview|canary)[-.]?\d*(?:\.\d+)*)?";
/// Where even `0.5` could be a setting.
const FULL: &str = r"v?\d+\.\d+\.\d+(?:[-.]?(?:alpha|beta|rc|dev|post|pre|preview|canary)[-.]?\d*(?:\.\d+)*)?";

/// Before a version, the version `v` or the hash `h`, and after it.
struct Rule(Option<Regex>);

impl Rule {
    /// `{V}`, `{D}` and `{F}` in `source` are a version, a dotted and a full
    /// one, `{H40}` and `{H64}` a hash. The groups `a` and `b` are kept. A
    /// pattern that did not compile would match nothing, and then every change
    /// counts as code.
    fn new(source: &str) -> Self {
        let mut source = source.to_owned();
        for (name, pattern) in [("{V}", VERSION), ("{D}", DOTTED), ("{F}", FULL)] {
            source = source.replace(name, &format!("(?P<v>{pattern})"));
        }
        for length in ["40", "64"] {
            source = source.replace(&format!("{{H{length}}}"), &format!("(?P<h>[0-9a-f]{{{length}}})"));
        }
        Self(Regex::new(&source).ok())
    }
}

/// A line without its versions and hashes, and these.
#[derive(Debug, Default)]
struct Line {
    masked: String,
    versions: Vec<String>,
    hashes: Vec<String>,
}

impl Line {
    fn new(kind: Kind, line: &str) -> Self {
        let mut found = Self { masked: line.to_owned(), ..Self::default() };
        let lower = line.to_lowercase();
        if lower.contains("tls") || lower.contains("ssl") {
            // The lowest version of a protocol is a security setting.
            return found;
        }
        for Rule(rule) in kind.rules() {
            let Some(rule) = rule else { continue };
            let masked = rule.replace_all(&found.masked, |groups: &Captures<'_>| {
                let group = |name: &str| groups.name(name).map(|group| group.as_str().to_owned());
                let what = match (group("v"), group("h")) {
                    (Some(version), _) => {
                        found.versions.push(version);
                        "<version>"
                    }
                    (None, hash) => {
                        found.hashes.extend(hash);
                        "<hash>"
                    }
                };
                format!("{}{what}{}", group("a").unwrap_or_default(), group("b").unwrap_or_default())
            });
            found.masked = masked.into_owned();
        }
        found
    }

    /// Whether `new` is this line with higher versions. Another hash alone may
    /// be anything: it needs a higher version next to it.
    fn is_raised_by(&self, new: &Self) -> bool {
        if self.masked != new.masked || self.versions.len() != new.versions.len() {
            return false;
        }
        let steps: Option<Vec<bool>> =
            self.versions.iter().zip(&new.versions).map(|(old, new)| rises(old, new)).collect();
        steps.is_some_and(|steps| self.hashes == new.hashes || steps.contains(&true))
    }
}

/// Whether `new` is higher than `old`; `None` when it is lower or cannot be
/// compared. Four numbers can be an address.
fn rises(old: &str, new: &str) -> Option<bool> {
    fn parts(version: &str) -> Option<([u64; 3], &str)> {
        let version = version.strip_prefix('v').unwrap_or(version);
        let end = version.find(|c: char| !c.is_ascii_digit() && c != '.').unwrap_or(version.len());
        let (numbers, rest) = version.split_at(end);
        let mut found = [0; 3];
        for (at, number) in numbers.trim_end_matches('.').split('.').enumerate() {
            *found.get_mut(at)? = number.parse().ok()?;
        }
        Some((found, rest))
    }
    if old == new {
        return Some(false);
    }
    let ((old, was), (new, is)) = (parts(old)?, parts(new)?);
    match new.cmp(&old) {
        Ordering::Greater => Some(true),
        // Out of the pre-release, or only written in another way.
        Ordering::Equal if is.is_empty() => Some(!was.is_empty()),
        _ => None,
    }
}

static JSON: LazyLock<[Rule; 2]> = LazyLock::new(|| {
    [
        Rule::new(r#"^(?P<a>\s*"[^"]+"\s*:\s*"(?:[~^=]|[<>]=?)\s*){V}(?P<b>"\s*,?\s*)$"#),
        Rule::new(r#"^(?P<a>\s*"[^"]+"\s*:\s*"){F}(?P<b>"\s*,?\s*)$"#),
    ]
});
static REQUIREMENTS: LazyLock<[Rule; 1]> =
    LazyLock::new(|| [Rule::new(r"(?P<a>(?:===?|~=|!=|[<>]=?)\s*){V}(?P<b>\s*(?:[,;#\\]|$))")]);
static TOML: LazyLock<[Rule; 4]> = LazyLock::new(|| {
    [
        // `"name[extra]>=1.0`, and the bounds that follow.
        Rule::new(r#"(?P<a>["'](?:[\w.-]+(?:\[[^\]"']*\])?\s*)?(?:===?|~=|!=|[<>]=?|\^|~)\s*){V}(?P<b>\s*["',;])"#),
        Rule::new(r#"(?P<a><version>\s*,\s*(?:~=|!=|[<>]=?)\s*){V}(?P<b>\s*["',;])"#),
        Rule::new(r#"^(?P<a>\s*version\s*=\s*["']){D}(?P<b>["'])"#),
        Rule::new(r#"(?P<a>["']){F}(?P<b>["'])"#),
    ]
});
static GO_MOD: LazyLock<[Rule; 2]> = LazyLock::new(|| {
    [
        Rule::new(r"^(?P<a>\s*(?:require\s+)?[\w./~-]+\s+)(?P<v>v\d+\.\d+\.\d+[\w.+-]*)(?P<b>\s*(?://.*)?)$"),
        Rule::new(r"^(?P<a>go\s+|toolchain\s+go){V}(?P<b>\s*)$"),
    ]
});
static XML: LazyLock<[Rule; 1]> =
    LazyLock::new(|| [Rule::new(r#"(?i)(?P<a>\bversion="|version>|<targetframework>net){V}(?P<b>"|<)"#)]);
static PLAIN: LazyLock<[Rule; 1]> = LazyLock::new(|| [Rule::new(r"^(?P<a>\s*(?:[a-z][a-z-]*[ \t-]+)?){V}(?P<b>\s*)$")]);
static DOCKERFILE: LazyLock<[Rule; 3]> = LazyLock::new(|| {
    [
        Rule::new(r"^(?P<a>\s*(?i:FROM)\s+(?:--platform=\S+\s+)?[^\s:@]+(?::\d+/[^\s:@]+)?:){V}(?P<b>\b)"),
        Rule::new(r"^(?P<a>\s*(?i:FROM)\s+\S+@sha256:){H64}(?P<b>\b)"),
        Rule::new(r#"^(?P<a>\s*(?:ARG|ENV)\s+\w*VERSION=["']?){V}(?P<b>["']?\s*)$"#),
    ]
});
static YAML: LazyLock<[Rule; 8]> = LazyLock::new(|| {
    [
        Rule::new(r#"^(?P<a>\s*(?:-\s+)?image:\s*["']?[^\s:@"']+(?::\d+/[^\s:@"']+)?:){V}(?P<b>\b)"#),
        // `name: db:5432` is an address, `name: node:20-alpine` an image.
        Rule::new(r#"^(?P<a>\s*(?:-\s+)?name:\s*["']?[^\s:@"']+(?::\d+/[^\s:@"']+)?:){D}(?P<b>\b)"#),
        Rule::new(r#"^(?P<a>\s*(?:-\s+)?name:\s*["']?[^\s:@"']+(?::\d+/[^\s:@"']+)?:){V}(?P<b>-[a-z])"#),
        Rule::new(r#"^(?P<a>\s*(?:-\s+)?(?:image|name):\s*["']?[^\s"']+@sha256:){H64}(?P<b>\b)"#),
        Rule::new(
            r#"^(?P<a>\s*(?:-\s+)?["']?[\w.-]*(?i:version|tag|rev|revision)["']?:\s*["']?){V}(?P<b>\b[^"'\s]*["']?\s*)$"#,
        ),
        Rule::new(r"^(?P<a>\s*(?:-\s+)?uses:\s*[\w./-]+@){H40}(?P<b>\s*(?:#.*)?)$"),
        Rule::new(r"^(?P<a>\s*(?:-\s+)?uses:\s*[\w./-]+@){V}(?P<b>\s*(?:#.*)?)$"),
        Rule::new(r"^(?P<a>\s*(?:-\s+)?uses:.*#\s*){V}(?P<b>\s*)$"),
    ]
});

/// What shows that lines of a file are the text of a script or of another
/// file: a YAML block, a string of several lines, a here-document, shell.
static SCRIPT: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r#"[:-]\s+[|>][-+\d]*\s*(?:#.*)?$|"{3}|'{3}|<<|&&|\|\||\$\(|\\$|#!"#).ok());

impl Kind {
    fn of(name: &str) -> Option<Self> {
        let lower = name.to_lowercase();
        let ends = |ends: &[&str]| ends.iter().any(|end| lower.ends_with(end));
        Some(match lower.as_str() {
            "package.json" => Self::Json,
            "pyproject.toml" | "cargo.toml" | "libs.versions.toml" => Self::Toml,
            "go.mod" => Self::GoMod,
            ".nvmrc" | ".node-version" | ".python-version" | ".tool-versions" | "runtime.txt" => Self::Plain,
            _ if lower.contains("requirements") && ends(&[".txt", ".in"]) => Self::Requirements,
            _ if ends(&[".csproj", ".fsproj"]) || lower == "directory.packages.props" => Self::Xml,
            _ if lower == "dockerfile" || lower.starts_with("dockerfile.") || ends(&[".dockerfile"]) => {
                Self::Dockerfile
            }
            _ if ends(&[".yaml", ".yml"]) => Self::Yaml,
            _ => return None,
        })
    }

    fn rules(self) -> &'static [Rule] {
        match self {
            Self::Json => &*JSON,
            Self::Requirements => &*REQUIREMENTS,
            Self::Toml => &*TOML,
            Self::GoMod => &*GO_MOD,
            Self::Xml => &*XML,
            Self::Plain => &*PLAIN,
            Self::Dockerfile => &*DOCKERFILE,
            Self::Yaml => &*YAML,
        }
    }

    /// Whether it names dependencies, which a lock file then follows.
    fn is_manifest(self) -> bool {
        matches!(self, Self::Json | Self::Requirements | Self::Toml | Self::GoMod | Self::Xml)
    }

    /// Whether `line` of a patch shows that text of a script is near.
    fn shows_script(self, line: &str) -> bool {
        match self {
            Self::Yaml | Self::Toml => SCRIPT.as_ref().is_none_or(|script| script.is_match(line)),
            Self::Dockerfile => line.contains("<<"),
            _ => false,
        }
    }
}

/// Whether each removed line comes back in the same place with a higher
/// version.
fn only_versions(kind: Kind, patch: &str, additions: Option<usize>, deletions: Option<usize>) -> bool {
    let (mut removed, mut added) = (Vec::new(), Vec::new());
    let (mut all_added, mut all_removed) = (0, 0);
    // One more line of context, which ends the last block.
    for line in patch.lines().chain([" "]) {
        if kind.shows_script(line) {
            return false;
        }
        if let Some(line) = line.strip_prefix('-') {
            removed.push(Line::new(kind, line));
            all_removed += 1;
        } else if let Some(line) = line.strip_prefix('+') {
            added.push(Line::new(kind, line));
            all_added += 1;
        } else if !line.starts_with('\\') {
            if removed.len() != added.len() || !removed.iter().zip(&added).all(|(old, new)| old.is_raised_by(new)) {
                return false;
            }
            removed.clear();
            added.clear();
        }
    }
    // GitHub cuts long patches off.
    all_added > 0 && additions == Some(all_added) && deletions == Some(all_removed)
}

#[cfg(test)]
#[path = "code_changes_tests.rs"]
mod tests;
