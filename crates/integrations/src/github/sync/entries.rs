//! Dependency entries: which package a line is about and what it asks for.

use std::cmp::Ordering;
use std::sync::LazyLock;

use regex::Regex;

use super::text::Region;

/// The pattern is a constant, so a mistake in it shows in every test.
#[allow(clippy::unwrap_used)]
fn pattern(text: &str) -> Regex {
    Regex::new(text).unwrap()
}

/// A string in JSON, with the colon when it is a key.
pub(super) static JSON_STRING: LazyLock<Regex> = LazyLock::new(|| pattern(r#""(?:[^"\\]|\\.)*"(\s*:)?"#));
static VERSION: LazyLock<Regex> = LazyLock::new(|| pattern(r"\b\d+(?:\.[0-9A-Za-z*]+)*(?:[-+][0-9A-Za-z.-]+)?"));
static REQUIREMENT: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"^([A-Za-z0-9][A-Za-z0-9._-]*)\s*(\[[^\]]*\])?\s*([^;@]*?)\s*(;.*)?$"));
static QUOTED: LazyLock<Regex> = LazyLock::new(|| pattern(r#"^(?:"([^"]*)"|'([^']*)')$"#));
/// A line of `requirements.txt`.
static BARE: LazyLock<Regex> = LazyLock::new(|| pattern(r"^[A-Za-z0-9][A-Za-z0-9._-]*\s*(\[[^\]]*\])?\s*[=<>~!]="));
static JSON_FIELD: LazyLock<Regex> = LazyLock::new(|| pattern(r#"^"([^"]+)"\s*:\s*("[^"]*")$"#));
static TOML_FIELD: LazyLock<Regex> =
    LazyLock::new(|| pattern(r#"^("?[A-Za-z0-9_-]+"?(?:\.[a-z-]+)?)\s*=\s*("[^"]*"|\{.*\}|\[.*\])\s*$"#));
static TABLE: LazyLock<Regex> = LazyLock::new(|| pattern(r#"^\{ name = "[^"]+".*\}$"#));
static TABLE_VERSION: LazyLock<Regex> = LazyLock::new(|| pattern(r#"\b(?:specifier|version) = "([^"]*)""#));

/// One dependency.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Entry {
    /// The package, with what tells two entries for it apart (extras, marker).
    pub key: String,
    /// What is asked of it.
    pub value: String,
}

/// A Python requirement: `httpx[http2]>=0.28,<0.29; python_version < "3.13"`.
pub(super) fn requirement(text: &str) -> Option<Entry> {
    let found = REQUIREMENT.captures(text.trim())?;
    let part = |i| found.get(i).map_or("", |m| m.as_str());
    let name = part(1).to_lowercase().replace(['_', '.'], "-");
    Some(Entry { key: format!("{name}{}{}", part(2), part(4)), value: part(3).to_owned() })
}

/// The entry a line of a manifest or lock file is, if it is one.
fn entry(line: &str) -> Option<Entry> {
    let line = line.trim();
    if let Some(quoted) = QUOTED.captures(line) {
        return requirement(quoted.get(1).or(quoted.get(2))?.as_str());
    }
    if BARE.is_match(line) {
        return requirement(line);
    }
    if TABLE.is_match(line) {
        let versions = TABLE_VERSION.captures_iter(line).filter_map(|c| Some(c.get(1)?.as_str()));
        let value = versions.collect::<Vec<_>>().join(" ");
        return Some(Entry { key: TABLE_VERSION.replace_all(line, "#").into_owned(), value });
    }
    let field = JSON_FIELD.captures(line).or_else(|| TOML_FIELD.captures(line))?;
    Some(Entry { key: field[1].trim_matches('"').to_owned(), value: field[2].to_owned() })
}

/// Which of two versions is newer; `None` when that takes knowledge of a
/// packaging system.
pub(super) fn compare_versions(a: &str, b: &str) -> Option<Ordering> {
    if a == b {
        return Some(Ordering::Equal);
    }
    let parts = |text: &str| text.split('.').map(|part| part.parse::<u64>().ok()).collect::<Option<Vec<_>>>();
    let (mut a, mut b) = (parts(a)?, parts(b)?);
    let length = a.len().max(b.len());
    a.resize(length, 0);
    b.resize(length, 0);
    Some(a.cmp(&b))
}

/// Both sides changed what is asked of a package: whether ours can stay. Only
/// when nothing but versions differs and none of ours is older. Taking an older
/// version than the base branch has would undo somebody's update.
pub(super) fn ours_stays(ours: &str, theirs: &str) -> bool {
    let versions = |text| VERSION.find_iter(text).map(|m| m.as_str()).collect::<Vec<_>>();
    let (a, b) = (versions(ours), versions(theirs));
    ours == theirs
        || VERSION.replace_all(ours, "#") == VERSION.replace_all(theirs, "#")
            && a.len() == b.len()
            && a.iter().zip(b).all(|(a, b)| compare_versions(a, b).is_some_and(Ordering::is_ge))
}

/// Merge one entry; `Err` when that needs a decision.
pub(super) fn merge_one<T: PartialEq>(
    base: Option<T>,
    ours: Option<T>,
    theirs: Option<T>,
    both: impl FnOnce(Option<T>, T, T) -> Result<T, ()>,
) -> Result<Option<T>, ()> {
    if ours == theirs || theirs == base {
        return Ok(ours);
    }
    if ours == base {
        return Ok(theirs);
    }
    match (ours, theirs) {
        (Some(ours), Some(theirs)) => both(base, ours, theirs).map(Some),
        // Removed by one side, changed by the other.
        _ => Err(()),
    }
}

/// `ours` with the keys only `theirs` has, each after the one it follows there.
pub(super) fn merged_order(ours: &[String], theirs: &[String]) -> Vec<String> {
    let mut order = ours.to_vec();
    for (at, key) in theirs.iter().enumerate() {
        if !order.contains(key) {
            let before = theirs[..at].iter().rev().find_map(|k| order.iter().position(|o| o == k));
            order.insert(before.map_or(0, |i| i + 1), key.clone());
        }
    }
    order
}

/// Settle a region in which every line is one dependency, entry by entry.
pub(super) fn settle(region: Region<'_>) -> Option<Vec<String>> {
    let [base, ours, theirs] = [parse(region[0])?, parse(region[1])?, parse(region[2])?];
    let keys = |side: &[Line<'_>]| side.iter().map(|(entry, _)| entry.key.clone()).collect::<Vec<_>>();
    let mut merged = Vec::new();
    for key in merged_order(&keys(&ours), &keys(&theirs)) {
        let of = |side: &Vec<Line<'_>>| side.iter().position(|(entry, _)| entry.key == key);
        let (base, ours, theirs) = (
            of(&base).map(|i| base[i].clone()),
            of(&ours).map(|i| ours[i].clone()),
            of(&theirs).map(|i| theirs[i].clone()),
        );
        let both = |_, ours: (Entry, _), theirs: (Entry, _)| {
            ours_stays(&ours.0.value, &theirs.0.value).then_some(ours).ok_or(())
        };
        merged.extend(merge_one(base, ours, theirs, both).ok()?.map(|(_, line)| line));
    }
    // In JSON the last entry has no comma; in TOML it may, and a table has none.
    let lines = || region.into_iter().flatten();
    let has_comma = |line: &&str| line.trim_end().ends_with(',');
    let separated = lines().any(has_comma) || lines().any(|line| JSON_FIELD.is_match(line.trim()));
    let last_comma = region[1].last().or(region[2].last()).is_some_and(has_comma);
    let line_end = if lines().any(|line| line.ends_with("\r\n")) { "\r\n" } else { "\n" };
    let count = merged.len();
    let finish = |(i, line): (usize, &str)| {
        let comma = if separated && (i + 1 < count || last_comma) { "," } else { "" };
        format!("{line}{comma}{line_end}")
    };
    Some(merged.into_iter().enumerate().map(finish).collect())
}

/// An entry and its line without comma and line end.
type Line<'a> = (Entry, &'a str);

/// `None` when a line is something else, or two are about the same.
fn parse<'a>(lines: &'a [&'a str]) -> Option<Vec<Line<'a>>> {
    let mut parsed: Vec<Line<'a>> = Vec::new();
    for line in lines {
        let line = line.trim_end();
        let line = line.strip_suffix(',').unwrap_or(line);
        let entry = entry(line)?;
        if parsed.iter().any(|(earlier, _)| earlier.key == entry.key) {
            return None;
        }
        parsed.push((entry, line));
    }
    Some(parsed)
}

#[cfg(test)]
mod tests {
    use super::super::text::merge;
    use super::*;

    #[test]
    fn a_newer_version_of_ours_stays() {
        for (ours, theirs, stays) in [
            (">=0.29,<0.30", ">=0.28.1,<0.29", true),
            (">=0.28.1,<0.29", ">=0.29,<0.30", false),
            (">=1.10", ">=1.9", true),
            ("\"^2\"", "\"^1.4.0\"", true),
            // One bound up, one down.
            (">=2,<3", ">=1,<4", false),
            // Something else than a version differs.
            ("{ version = \"2\" }", "{ version = \"1\", features = [\"http2\"] }", false),
            (">=2", "==1", false),
            // Pre-releases have rules of their own.
            ("\"2.0.0-rc.2\"", "\"2.0.0-rc.1\"", false),
        ] {
            assert_eq!(ours_stays(ours, theirs), stays, "{ours} {theirs}");
        }
    }

    #[test]
    fn neighbouring_dependencies_are_merged_one_by_one() {
        let toml = |a: &str, b: &str| format!("deps = [\n    \"httpx{a}\",\n    \"uvicorn[standard]{b}\",\n]\n");
        let texts = [toml(">=1", ">=1"), toml(">=2", ">=1"), toml(">=1", ">=3")];
        assert_eq!(merge(texts.each_ref().map(String::as_str), &settle), Some(toml(">=2", ">=3")));

        // Added at the end of an object, where the comma moves.
        let json = |rest: &str| format!("{{\n  \"dependencies\": {{\n    \"a\": \"1.0.0\"{rest}\n  }}\n}}\n");
        let texts = [json(""), json(",\n    \"b\": \"2.0.0\""), json(",\n    \"c\": \"3.0.0\"")];
        let merged = merge(texts.each_ref().map(String::as_str), &settle).unwrap();
        assert_eq!(merged, json(",\n    \"c\": \"3.0.0\",\n    \"b\": \"2.0.0\""));

        let uv = |a: &str, b: &str| {
            format!("    {{ name = \"a\", specifier = \"{a}\" }},\n    {{ name = \"b\", marker = \"x\", specifier = \"{b}\" }},\n")
        };
        let texts = [uv(">=1", ">=1"), uv(">=2", ">=1"), uv(">=1", ">=2")];
        assert_eq!(merge(texts.each_ref().map(String::as_str), &settle), Some(uv(">=2", ">=2")));
    }

    #[test]
    fn what_needs_a_decision_is_left() {
        let line = |spec: &str| format!("a = \"1\"\n{spec}b = \"1\"\n");
        for (ours, theirs) in [
            // Removed here, updated there.
            ("", "x = \"2\"\n"),
            ("x = \"2\"\n", "x = \"3\"\n"),
            ("x = \"2\"\n", "# why\nx = \"1\"\n"),
        ] {
            let texts = [line("x = \"1\"\n"), line(ours), line(theirs)];
            assert_eq!(merge(texts.each_ref().map(String::as_str), &settle), None, "{ours} {theirs}");
        }
    }
}
