//! Workflow files of GitHub Actions: versions may go up, nothing else.
//!
//! A pushed workflow runs at once, possibly with secrets. So a line may only
//! differ in values that have a rule, and what is left of the line must be the
//! same text.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::{Range, RangeInclusive};

use granit_parser::ScalarStyle;

use super::yaml::{self, Node, Part};
use super::{versions, Kind, Versions, Violation};
use crate::github::sync::change::DIR;

/// Larger files are not looked at.
const MAX_FILE: usize = 256 << 10;

/// Exactly `.github/workflows/<name>.yml`, as GitHub looks for them.
pub(super) fn covers(path: &str) -> bool {
    let name = path.strip_prefix(DIR).and_then(|rest| rest.strip_prefix('/'));
    name.is_some_and(|name| {
        let stem = name.strip_suffix(".yml").or(name.strip_suffix(".yaml")).unwrap_or_default();
        !stem.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || "._- ".contains(c))
    })
}

/// What a value is for.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Role {
    Uses,
    Tool,
    Image,
    Script,
}

fn is_version_key(key: &str) -> bool {
    key == "version" || key.ends_with("-version") || key.ends_with("_version")
}

fn role(path: &[Part]) -> Option<Role> {
    // Items of lists are `#`.
    let names: Vec<&str> = path
        .iter()
        .map(|part| match part {
            Part::Key(key) => key.as_str(),
            Part::Item(_) => "#",
        })
        .collect();
    let env = |key: &str| key.to_ascii_uppercase().contains("VERSION").then_some(Role::Tool);
    match names[..] {
        ["jobs", _, "uses"] | ["jobs", _, "steps", "#", "uses"] => Some(Role::Uses),
        ["jobs", _, "steps", "#", "run"] => Some(Role::Script),
        ["jobs", _, "container"] | ["jobs", _, "container", "image"] | ["jobs", _, "services", _, "image"] => {
            Some(Role::Image)
        }
        ["jobs", _, "with", key] | ["jobs", _, "steps", "#", "with", key] => is_version_key(key).then_some(Role::Tool),
        ["env", key] | ["jobs", _, "env", key] | ["jobs", _, "steps", "#", "env", key] => env(key),
        ["jobs", _, "strategy", "matrix", _, ..] => Some(Role::Tool),
        _ => None,
    }
}

/// The values that name an action or image, exactly as they are. A commit or
/// digest among them is in use already.
pub(in crate::github::sync::change) fn pins(text: &str) -> BTreeSet<String> {
    let nodes = yaml::nodes(text).unwrap_or_default();
    let pin = |node: &Node| matches!(role(&node.path), Some(Role::Uses | Role::Image));
    nodes.into_iter().filter(|node| node.kind == yaml::Kind::Scalar && pin(node)).map(|node| node.value).collect()
}

/// What a workflow uses, and the value that says which version of it.
pub(in crate::github::sync::change) type Dependency = (String, String);

/// The one that a value of `nodes` is about.
fn dependency(node: &Node, nodes: &[Node]) -> Option<Dependency> {
    let name = match (role(&node.path)?, &node.path[..]) {
        (Role::Uses, _) => node.value.split_once('@')?.0.to_owned(),
        (Role::Image, _) => image_parts(&node.value).0.to_owned(),
        // Many actions have a `version`: it is that of the action.
        (Role::Tool, [step @ .., Part::Key(with), Part::Key(key)]) if with == "with" => {
            let is_uses = |path: &[Part]| matches!(path, [of @ .., Part::Key(key)] if key == "uses" && of == step);
            let action = nodes.iter().find(|node| is_uses(&node.path))?;
            format!("{} {key}", action.value.split('@').next()?)
        }
        (Role::Tool, path) => {
            let key = path.iter().rev().find_map(|part| match part {
                Part::Key(key) => Some(key),
                Part::Item(_) => None,
            })?;
            // Of what, nobody can tell.
            (!key.eq_ignore_ascii_case("version")).then(|| key.clone())?
        }
        (Role::Script, _) => return None,
    };
    Some((name, node.value.clone()))
}

/// The versions `after` has of what `before` uses in other versions only.
pub(in crate::github::sync::change) fn updates(before: &str, after: &str) -> BTreeSet<Dependency> {
    let all = |text| -> BTreeSet<Dependency> {
        let nodes = yaml::nodes(text).unwrap_or_default();
        let values = nodes.iter().filter(|node| node.kind == yaml::Kind::Scalar);
        values.filter_map(|node| dependency(node, &nodes)).collect()
    };
    let (old, new) = (all(before), all(after));
    let was_used = |(name, _): &&Dependency| old.iter().any(|(old, _)| old == name);
    new.difference(&old).filter(was_used).cloned().collect()
}

fn is_commit(reference: &str) -> bool {
    reference.len() == 40 && reference.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn action(before: &str, after: &str, known: &BTreeSet<String>) -> Result<(), String> {
    let (Some((old_action, old)), Some((new_action, new))) = (before.split_once('@'), after.split_once('@')) else {
        return Err("only an action with a version (owner/name@version) may be updated".into());
    };
    if old_action != new_action || old_action.starts_with('.') || old_action.contains(':') {
        return Err("another action is used".into());
    }
    if is_commit(new) {
        let why = "the commit is not used by a workflow yet; GitHub would also run one of a fork";
        return if known.contains(after) { Ok(()) } else { Err(why.into()) };
    }
    versions::tag(old, new)
}

/// Name, tag and digest.
fn image_parts(image: &str) -> (&str, &str, Option<&str>) {
    let (image, digest) = image.split_once('@').map_or((image, None), |(image, digest)| (image, Some(digest)));
    match image.rsplit_once(':') {
        Some((name, tag)) if !tag.contains('/') => (name, tag, digest),
        _ => (image, "", digest),
    }
}

fn image(before: &str, after: &str, known: &BTreeSet<String>) -> Result<(), String> {
    let ((old_name, old_tag, old_digest), (new_name, new_tag, new_digest)) = (image_parts(before), image_parts(after));
    if old_name != new_name || old_name.contains("${{") {
        return Err("another image is used".into());
    }
    match (old_digest, new_digest) {
        (Some(_), None) => return Err("the image is no longer pinned to a digest".into()),
        (_, Some(_)) if !known.contains(after) => return Err("the digest is not used by a workflow yet".into()),
        _ => {}
    }
    if old_tag == new_tag {
        return Ok(());
    }
    versions::image_tag(old_tag, new_tag)
}

/// The expressions of a line; `None` when one goes on elsewhere.
fn expressions(line: &str) -> Option<Vec<&str>> {
    let (mut found, mut rest) = (Vec::new(), line);
    while let Some((before, after)) = rest.split_once("${{") {
        if before.contains("}}") {
            return None;
        }
        let (inside, tail) = after.split_once("}}")?;
        found.push(inside.trim());
        rest = tail;
    }
    (!rest.contains("}}")).then_some(found)
}

/// A changed line of a script. What it does is for a person or an agent to
/// judge; that it cannot reach for secrets is not.
fn script_line(before: &str, after: &str) -> Result<(), String> {
    let (Some(old), Some(new)) = (expressions(before), expressions(after)) else {
        return Err("an expression spans several lines".into());
    };
    if new.iter().any(|expression| !old.contains(expression)) {
        return Err("a script gets a new ${{ }} expression".into());
    }
    let reaches = |text: &&str| {
        let text = text.to_ascii_lowercase();
        ["secrets", "token", "tojson"].iter().any(|word| text.contains(word))
    };
    if new.iter().any(reaches) {
        return Err("a changed line of a script uses a secret or a token".into());
    }
    Ok(())
}

/// Control and other than ASCII characters can make a line look like another.
fn printable(line: &str) -> bool {
    line.bytes().all(|b| (b' '..=b'~').contains(&b))
}

/// What parsers may count or end differently.
fn readable(text: &str) -> Result<(), String> {
    if text.len() > MAX_FILE {
        return Err(format!("the file is larger than {} KiB", MAX_FILE >> 10));
    }
    let odd = |c| matches!(c, '\u{85}' | '\u{2028}' | '\u{2029}' | '\u{feff}' | '\0');
    if text.contains(odd) || text.replace("\r\n", "\n").contains('\r') {
        return Err("the file has line breaks or marks that not every parser reads alike".into());
    }
    Ok(())
}

pub(super) fn check(file: &Versions<'_>, allow: &BTreeSet<Kind>, known: &BTreeSet<String>) -> Vec<Violation> {
    let violation = |line, why: String| Violation { path: file.path.to_owned(), line, why };
    if let Err(why) = readable(file.before).and_then(|()| readable(file.after)) {
        return vec![violation(None, why)];
    }
    let lines: Vec<_> = file.before.split('\n').zip(file.after.split('\n')).collect();
    let (before, after) = (file.before.split('\n').count(), file.after.split('\n').count());
    if before != after {
        return vec![violation(None, format!("lines were added or removed ({before} before, {after} after)"))];
    }
    let (old, new) = match (yaml::nodes(file.before), yaml::nodes(file.after)) {
        (Ok(old), Ok(new)) => (old, new),
        (Err((line, why)), _) | (_, Err((line, why))) => return vec![violation(Some(line), why)],
    };
    let differ = |(old, new): &(&Node, &Node)| old.path != new.path || old.kind != new.kind;
    if let Some((_, node)) = old.iter().zip(&new).find(differ) {
        return vec![violation(Some(node.span.start.line()), "keys or items changed".into())];
    }
    if old.len() != new.len() {
        return vec![violation(None, "keys or items were added or removed".into())];
    }
    let mut check = Check { allow, known, lines, tokens: BTreeMap::new(), settled: BTreeSet::new(), found: Vec::new() };
    let nodes = &new;
    let may_come = |node: &Node| {
        let listed = |only: &BTreeSet<_>| dependency(node, nodes).is_some_and(|found| only.contains(&found));
        // What is no version at all has a reason of its own.
        role(&node.path).is_none() || file.only.is_none_or(listed)
    };
    for (old, new) in old.iter().zip(nodes).filter(|(_, new)| new.kind == yaml::Kind::Scalar) {
        if old.value == new.value && old.style.kind() == new.style.kind() {
            continue;
        }
        if may_come(new) {
            check.value(old, new);
        } else {
            let why = "only the base branch has this file, so only what the pull request itself updates in other \
                       workflows may change here, and to the same version";
            check.refuse(new.span.start.line()..=new.span.end.line(), format!("{}: {why}", name(&new.path)));
        }
    }
    check.text();
    check.found.sort();
    check.found.into_iter().map(|(line, why)| violation(Some(line), why)).collect()
}

/// A value that differs and where it is written: columns before and after.
struct Token {
    before: Range<usize>,
    after: Range<usize>,
    role: Role,
}

struct Check<'a> {
    allow: &'a BTreeSet<Kind>,
    known: &'a BTreeSet<String>,
    /// Before and after.
    lines: Vec<(&'a str, &'a str)>,
    /// Lines count from 1 from here on.
    tokens: BTreeMap<usize, Vec<Token>>,
    /// Lines that need no further look.
    settled: BTreeSet<usize>,
    found: Vec<(usize, String)>,
}

impl Check<'_> {
    fn line(&self, number: usize) -> (&str, &str) {
        self.lines.get(number.wrapping_sub(1)).copied().unwrap_or_default()
    }

    fn refuse(&mut self, lines: RangeInclusive<usize>, why: impl Into<String>) {
        self.found.push((*lines.start(), why.into()));
        self.settled.extend(lines);
    }

    /// Whether this value may become that one. Its text is looked at later.
    fn value(&mut self, old: &Node, new: &Node) {
        let (first, last) = (new.span.start.line(), new.span.end.line());
        let Some(role) = role(&new.path) else {
            return self.refuse(first..=last, format!("{} may not change", name(&new.path)));
        };
        let kind = match role {
            Role::Uses => Kind::ActionVersions,
            Role::Tool => Kind::ToolVersions,
            Role::Image => Kind::ImageVersions,
            Role::Script => Kind::Scripts,
        };
        if !self.allow.contains(&kind) {
            return self.refuse(first..=last, format!("{} may not change here", name(&new.path)));
        }
        if matches!(new.style, ScalarStyle::Literal { .. } | ScalarStyle::Folded { .. }) {
            return self.block(old, new, role);
        }
        if [old, new].iter().any(|node| node.span.start.line() != first || node.span.end.line() != first) {
            return self.refuse(first..=last, format!("{} spans several lines", name(&new.path)));
        }
        let checked = match role {
            Role::Uses => action(&old.value, &new.value, self.known),
            Role::Image => image(&old.value, &new.value, self.known),
            Role::Script => script_line(&old.value, &new.value),
            Role::Tool if new.style.is_plain() && versions::loses_digits(&new.value) => {
                Err(format!("{0} without quotes is a number and loses its zero: write '{0}'", new.value))
            }
            Role::Tool => versions::tool(&old.value, &new.value),
        };
        if let Err(why) = checked {
            return self.refuse(first..=first, format!("{}: {why}", name(&new.path)));
        }
        let columns = |node: &Node| node.span.start.col()..node.span.end.col();
        let (line, token) = (self.line(first), Token { before: columns(old), after: columns(new), role });
        if !is_written(line.0, &token.before, &old.value) || !is_written(line.1, &token.after, &new.value) {
            return self.refuse(first..=first, format!("{} is written with escapes", name(&new.path)));
        }
        self.tokens.entry(first).or_default().push(token);
    }

    /// The lines of a script below its key. They are found by their
    /// indentation, which is what makes them part of it.
    fn block(&mut self, old: &Node, new: &Node, role: Role) {
        let (Some((key, column)), true) = (new.key, old.key == new.key && old.style.kind() == new.style.kind()) else {
            let line = new.span.start.line();
            return self.refuse(line..=line, format!("{} is written in another way", name(&new.path)));
        };
        if role != Role::Script {
            return self.refuse(key..=key, format!("{} spans several lines", name(&new.path)));
        }
        let belongs = |line: &str| line.trim().is_empty() || line.len() - line.trim_start_matches(' ').len() > column;
        for number in key + 1..=self.lines.len() {
            let (before, after) = self.line(number);
            if !belongs(before) || !belongs(after) {
                break;
            }
            let checked = if before == after { Ok(()) } else { script_line(before, after) };
            // Anything else about the line is checked with the others.
            match checked {
                Ok(()) if printable(without_cr(after)) => drop(self.settled.insert(number)),
                Ok(()) => {}
                Err(why) => self.refuse(number..=number, why),
            }
        }
    }

    /// Every line that changed must be the same but for the values in it.
    fn text(&mut self) {
        for (at, (before, after)) in std::mem::take(&mut self.lines).into_iter().enumerate() {
            let number = at + 1;
            if before == after || self.settled.contains(&number) {
                continue;
            }
            let tokens = self.tokens.remove(&number).unwrap_or_default();
            let checked = if before.ends_with('\r') != after.ends_with('\r') {
                Err("the line break changed".into())
            } else {
                same_but_for(&tokens, without_cr(before), without_cr(after))
            };
            if let Err(why) = checked {
                self.found.push((number, why));
            }
        }
    }
}

fn without_cr(line: &str) -> &str {
    line.strip_suffix('\r').unwrap_or(line)
}

/// `jobs.build.steps.0.run`
fn name(path: &[Part]) -> String {
    let part = |part: &Part| match part {
        Part::Key(key) => key.chars().take(60).collect(),
        Part::Item(at) => at.to_string(),
    };
    path.iter().map(part).collect::<Vec<_>>().join(".")
}

/// Whether the value stands there as it is, with or without quotes.
fn is_written(line: &str, columns: &Range<usize>, value: &str) -> bool {
    let Some(raw) = line.get(columns.clone()) else { return false };
    raw == value || ["'", "\""].iter().any(|quote| raw == format!("{quote}{value}{quote}"))
}

fn same_but_for(tokens: &[Token], before: &str, after: &str) -> Result<(), String> {
    if !printable(before) || !printable(after) {
        return Err("a changed line has characters other than printable ASCII".into());
    }
    let elsewhere = || "something other than a version changed in this line".to_owned();
    let (mut old_at, mut new_at) = (0, 0);
    for token in tokens {
        let old = before.get(old_at..token.before.start);
        if old.is_none() || old != after.get(new_at..token.after.start) {
            return Err(elsewhere());
        }
        (old_at, new_at) = (token.before.end, token.after.end);
    }
    let (old, new) = (before.get(old_at..).unwrap_or_default(), after.get(new_at..).unwrap_or_default());
    if old == new && !tokens.is_empty() {
        return Ok(());
    }
    // `uses: a/b@<commit> # v4.1.0`
    if !tokens.last().is_some_and(|token| token.role == Role::Uses) || !(old.starts_with(' ') && new.starts_with(' ')) {
        return Err(elsewhere());
    }
    versions::comment_change(old, new)
}
