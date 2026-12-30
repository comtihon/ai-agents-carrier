//! Whether a pull request changes code or only versions.
//!
//! Decided from the changed files alone, never by an agent. "No code" is:
//! every changed file is modified in place and is a lock file, or a file of a
//! kind listed in [`Kind`] in which each changed line is the line it replaces
//! with another version. Everything else counts as code: added, deleted and
//! renamed files, a new dependency, an image of another name, and whatever
//! GitHub does not show completely.

use std::sync::LazyLock;

use carrier_core::Value;
use regex::Regex;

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
    let Some(count) = count.and_then(|count| usize::try_from(count).ok()).filter(|count| *count <= MAX_FILES) else {
        return Ok(true);
    };
    let mut seen = 0;
    for page in 1..=count.div_ceil(PAGE) {
        let path = format!("/repos/{}/pulls/{number}/files?per_page={PAGE}&page={page}", repo.as_str());
        let listed = client.get(&path, "listing the files of the pull request").await?;
        let files = items(&listed);
        if files.iter().any(is_code) {
            return Ok(true);
        }
        seen += files.len();
    }
    Ok(seen != count)
}

fn is_code(file: &Value) -> bool {
    if file["status"] != "modified" {
        return true;
    }
    let path = text(&file["filename"]);
    let name = path.rsplit('/').next().unwrap_or_default();
    if is_lock_file(name) {
        return false;
    }
    let (Some(kind), Some(patch)) = (Kind::of(name), file["patch"].as_str()) else { return true };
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
    /// called like a version. Never the text of a script.
    Yaml,
}

/// A version, and what may mark it as a pre-release. Another variant of an
/// image (`-alpine`) is no other version.
const VERSION: &str = r"v?\d+(?:\.\d+)*(?:[-.]?(?:alpha|beta|rc|dev|post|pre|preview|canary)[-.]?\d*(?:\.\d+)*)?";
/// One that cannot be just a number.
const DOTTED: &str = r"v?\d+(?:\.\d+)+(?:[-.]?(?:alpha|beta|rc|dev|post|pre|preview|canary)[-.]?\d*(?:\.\d+)*)?";

/// Before a version, the version, and after it.
struct Rule(Option<Regex>);

impl Rule {
    /// `{V}` and `{D}` in `source` are a version and a dotted one. The groups
    /// `a` and `b` are kept. A pattern that did not compile would match
    /// nothing, and then every change counts as code.
    fn new(source: &str) -> Self {
        Self(Regex::new(&source.replace("{V}", VERSION).replace("{D}", DOTTED)).ok())
    }

    fn mask(&self, line: &str) -> String {
        match &self.0 {
            Some(rule) => rule.replace_all(line, "${a}<version>${b}").into_owned(),
            None => line.to_owned(),
        }
    }
}

static JSON: LazyLock<[Rule; 1]> =
    LazyLock::new(|| [Rule::new(r#"^(?P<a>\s*"[^"]+"\s*:\s*"(?:[~^=]|[<>]=?)?\s*){V}(?P<b>"\s*,?\s*)$"#)]);
static REQUIREMENTS: LazyLock<[Rule; 2]> = LazyLock::new(|| {
    [
        Rule::new(r"(?P<a>(?:===?|~=|!=|[<>]=?)\s*){V}(?P<b>\s*(?:[,;#\\]|$))"),
        Rule::new(r"(?P<a>--hash=sha256:)[0-9a-f]{64}(?P<b>\b)"),
    ]
});
static TOML: LazyLock<[Rule; 2]> = LazyLock::new(|| {
    [
        Rule::new(r#"(?P<a>["'\w\],]\s*(?:==|~=|!=|[<>]=?|\^|~)\s*){V}(?P<b>\s*["',;])"#),
        Rule::new(r#"(?P<a>["']){D}(?P<b>["',])"#),
    ]
});
static GO_MOD: LazyLock<[Rule; 2]> = LazyLock::new(|| {
    [
        Rule::new(r"^(?P<a>\s*(?:require\s+)?[\w./~-]+\s+)v\d+\.\d+\.\d+[\w.+-]*(?P<b>\s*(?://.*)?)$"),
        Rule::new(r"^(?P<a>go\s+|toolchain\s+go){V}(?P<b>\s*)$"),
    ]
});
static XML: LazyLock<[Rule; 1]> =
    LazyLock::new(|| [Rule::new(r#"(?i)(?P<a>\bversion="|version>|<targetframework>net){V}(?P<b>"|<)"#)]);
static PLAIN: LazyLock<[Rule; 1]> = LazyLock::new(|| [Rule::new(r"^(?P<a>\s*(?:[a-z][a-z-]*[ \t-]+)?){V}(?P<b>\s*)$")]);
static DOCKERFILE: LazyLock<[Rule; 3]> = LazyLock::new(|| {
    [
        Rule::new(r"^(?P<a>\s*(?i:FROM)\s+(?:--platform=\S+\s+)?[^\s:@]+(?::\d+/[^\s:@]+)?:){V}(?P<b>\b)"),
        Rule::new(r"^(?P<a>\s*(?i:FROM)\s+\S+@sha256:)[0-9a-f]{64}(?P<b>\b)"),
        Rule::new(r#"^(?P<a>\s*(?:ARG|ENV)\s+\w*VERSION=["']?){V}(?P<b>["']?\s*)$"#),
    ]
});
static YAML: LazyLock<[Rule; 5]> = LazyLock::new(|| {
    [
        Rule::new(r#"^(?P<a>\s*(?:-\s+)?(?:image|name):\s*["']?[^\s:@"']+(?::\d+/[^\s:@"']+)?:){V}(?P<b>\b)"#),
        Rule::new(r#"^(?P<a>\s*(?:-\s+)?(?:image|name):\s*["']?[^\s"']+@sha256:)[0-9a-f]{64}(?P<b>\b)"#),
        Rule::new(
            r#"^(?P<a>\s*(?:-\s+)?["']?[\w.-]*(?i:version|tag|rev|revision)["']?:\s*["']?){V}(?P<b>\b[^"'\s]*["']?\s*)$"#,
        ),
        Rule::new(r"^(?P<a>\s*(?:-\s+)?uses:\s*[\w./-]+@)(?:[0-9a-f]{40}|{V})(?P<b>\s*(?:#.*)?)$"),
        Rule::new(r"^(?P<a>\s*(?:-\s+)?uses:.*#\s*){V}(?P<b>\s*)$"),
    ]
});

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

    fn mask(self, line: &str) -> String {
        let lower = line.to_lowercase();
        if lower.contains("tls") || lower.contains("ssl") {
            // The lowest version of a protocol is a security setting.
            return line.to_owned();
        }
        let rules: &[Rule] = match self {
            Self::Json => &*JSON,
            Self::Requirements => &*REQUIREMENTS,
            Self::Toml => &*TOML,
            Self::GoMod => &*GO_MOD,
            Self::Xml => &*XML,
            Self::Plain => &*PLAIN,
            Self::Dockerfile => &*DOCKERFILE,
            Self::Yaml => &*YAML,
        };
        rules.iter().fold(line.to_owned(), |line, rule| rule.mask(&line))
    }
}

/// Whether each removed line comes back in the same place with another version.
fn only_versions(kind: Kind, patch: &str, additions: Option<usize>, deletions: Option<usize>) -> bool {
    let (mut removed, mut added) = (Vec::new(), Vec::new());
    let (mut all_added, mut all_removed) = (0, 0);
    // One more line of context, which ends the last block.
    for line in patch.lines().chain([" "]) {
        if let Some(line) = line.strip_prefix('-') {
            removed.push(kind.mask(line));
            all_removed += 1;
        } else if let Some(line) = line.strip_prefix('+') {
            added.push(kind.mask(line));
            all_added += 1;
        } else if !line.starts_with('\\') {
            if removed != added {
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
