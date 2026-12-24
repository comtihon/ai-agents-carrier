//! Versions as workflow files write them, and which change of one is an update.

use std::cmp::Ordering;

use crate::github::sync::entries::compare_versions;

/// Digits per part: more is a number that only looks like a version.
const MAX_DIGITS: usize = 6;

/// `4.1.0` of `v4.1.0`; `None` when it is not a plain version of at most
/// `parts` parts.
fn numbers(text: &str, parts: usize) -> Option<&str> {
    let numbers = text.strip_prefix('v').unwrap_or(text);
    let part = |part: &str| (1..=MAX_DIGITS).contains(&part.len()) && part.bytes().all(|b| b.is_ascii_digit());
    (numbers.split('.').count() <= parts && numbers.split('.').all(part)).then_some(numbers)
}

fn not_lower(before: &str, after: &str) -> Result<(), String> {
    match compare_versions(after, before) {
        Some(Ordering::Greater | Ordering::Equal) => Ok(()),
        _ => Err(format!("version {after} is lower than {before}")),
    }
}

/// `v4` → `v5.0.1`: complete versions, the missing parts being zero.
pub(super) fn tag(before: &str, after: &str) -> Result<(), String> {
    let (Some(old), Some(new)) = (numbers(before, 4), numbers(after, 4)) else {
        return Err("only a version tag may replace a version tag".into());
    };
    if before.starts_with('v') != after.starts_with('v') {
        return Err("the version is written in another way (v)".into());
    }
    not_lower(old, new)
}

/// `22` → `24.x`: a version of a tool, compared as far as both say it.
pub(super) fn tool(before: &str, after: &str) -> Result<(), String> {
    let read = |text: &'_ str| numbers(text.strip_suffix(".x").unwrap_or(text), 4).map(str::to_owned);
    let (Some(old), Some(new)) = (read(before), read(after)) else {
        return Err("only a plain version may replace a plain version".into());
    };
    if before.starts_with('v') != after.starts_with('v') {
        return Err("the version is written in another way (v)".into());
    }
    let shared = old.split('.').count().min(new.split('.').count());
    let start = |text: &str| text.split('.').take(shared).collect::<Vec<_>>().join(".");
    not_lower(&start(&old), &start(&new))
}

/// `22.1-slim` → `24.0-slim`.
pub(super) fn image_tag(before: &str, after: &str) -> Result<(), String> {
    let split = |text: &str| {
        let (version, suffix) = text.split_at(text.find('-').unwrap_or(text.len()));
        (version.to_owned(), suffix.to_owned())
    };
    let ((old, old_suffix), (new, new_suffix)) = (split(before), split(after));
    if old_suffix != new_suffix {
        return Err("the image's variant (the tag after the version) changed".into());
    }
    tag(&old, &new)
}

/// Whether YAML reads the unquoted text as a number that is written in another
/// way: `3.10` is 3.1 to GitHub.
pub(super) fn loses_digits(text: &str) -> bool {
    match text.split_once('.') {
        Some((_, after)) => !after.contains('.') && after.ends_with('0'),
        None => text.len() > 1 && text.starts_with('0'),
    }
}

/// `# v4.1.0` → `4.1.0`: a comment that is nothing but a version.
pub(super) fn comment(text: &str) -> Option<&str> {
    numbers(text.trim().strip_prefix('#')?.trim_start_matches(' '), 4)
}

/// Whether the version in a comment became lower.
pub(super) fn comment_change(before: &str, after: &str) -> Result<(), String> {
    match (comment(before), comment(after)) {
        (Some(old), Some(new)) => not_lower(old, new),
        _ => Err("a comment changed that is more than a version".into()),
    }
}
