//! `package-lock.json` as npm 7 and later write it (`lockfileVersion: 3`).

use std::cmp::Ordering;
use std::collections::BTreeSet;

use carrier_core::{Object, Value};
use serde::Serialize;

use super::entries::{compare_versions, merge_one, merged_order};
use super::lock::{undecided, Links, UNREADABLE};
use super::manifest::three_way;
use crate::shared::json::text;

const PACKAGES: &str = "packages";
/// What decides whether npm installs a package in an environment.
const FLAGS: [&str; 4] = ["dev", "devOptional", "optional", "peer"];

struct Lock {
    /// Everything but the packages.
    top: Object,
    /// By their place on disk; `""` is the project.
    packages: Object,
}

/// Part of the project, not downloaded.
fn is_local(path: &str) -> bool {
    !path.split('/').any(|part| part == "node_modules")
}

impl Lock {
    fn parse(text: &str) -> Option<Self> {
        let value: Value = serde_json::from_str(text).ok()?;
        // Older versions list everything a second time.
        if value["lockfileVersion"] != 3 || render(&value, text)? != text {
            return None;
        }
        let Value::Object(mut top) = value else { return None };
        let Some(Value::Object(packages)) = top.insert(PACKAGES.into(), Value::Null) else { return None };
        Some(Self { top, packages })
    }

    /// What `require(name)` in the package at `path` finds.
    fn resolve(&self, path: &str, name: &str) -> Option<String> {
        let mut directory = path;
        loop {
            let slash = if directory.is_empty() { "" } else { "/" };
            let candidate = format!("{directory}{slash}node_modules/{name}");
            if self.packages.contains_key(&candidate) {
                return Some(candidate);
            }
            if directory.is_empty() {
                return None;
            }
            directory = directory.rsplit_once('/').map_or("", |(parent, _)| parent);
        }
    }

    fn id(&self, path: &str) -> String {
        let package = &self.packages[path];
        if is_local(path) {
            return format!("{path}/");
        }
        let flags = FLAGS.into_iter().filter(|flag| package[*flag] == true).collect::<Vec<_>>().join(" ");
        format!("{path} {} {} {flags}", text(&package["version"]), text(&package["resolved"]))
    }

    fn links(&self) -> Links {
        let mut links = Links::default();
        for (path, package) in &self.packages {
            let kinds = ["dependencies", "optionalDependencies", "peerDependencies", "devDependencies"];
            let kinds = if is_local(path) { &kinds[..] } else { &kinds[..3] };
            for (name, range) in kinds.iter().filter_map(|kind| package[*kind].as_object()).flatten() {
                let found = self.resolve(path, name);
                // Also what is not there: an optional package may be missing.
                let used = found.as_ref().map_or_else(|| format!("{name}, not installed"), |found| self.id(found));
                links.pairs.insert((self.id(path), format!("{used} as {range}")));
                links.needs.entry(path.clone()).or_default().extend(found);
            }
            if package["link"] == true {
                links.needs.entry(path.clone()).or_default().insert(text(&package["resolved"]));
            }
        }
        links
    }

    fn unused(&self, links: &Links) -> BTreeSet<String> {
        let used = links.reachable(self.packages.keys().filter(|path| is_local(path)).cloned());
        self.packages.keys().filter(|path| !used.contains(*path)).cloned().collect()
    }
}

/// `value` indented as `like`.
fn render(value: &Value, like: &str) -> Option<String> {
    let second = like.lines().nth(1).unwrap_or_default();
    let indent = &second[..second.len() - second.trim_start().len()];
    let mut bytes = Vec::new();
    let formatter = serde_json::ser::PrettyFormatter::with_indent(indent.as_bytes());
    value.serialize(&mut serde_json::Serializer::with_formatter(&mut bytes, formatter)).ok()?;
    let text = String::from_utf8(bytes).ok()?;
    Some(if like.ends_with('\n') { text + "\n" } else { text })
}

fn both_changed(path: &str, base: Option<Value>, ours: Value, theirs: Value) -> Result<Value, ()> {
    if is_local(path) {
        return three_way(&mut Vec::new(), base, Some(ours), Some(theirs))?.ok_or(());
    }
    let base = base.ok_or(())?;
    let version = |package: &Value| text(&package["version"]);
    let updated_twice = version(&ours) != version(&base) && version(&theirs) != version(&base);
    let newer = compare_versions(&version(&ours), &version(&theirs)) == Some(Ordering::Greater);
    let same_use = FLAGS.iter().all(|flag| ours[*flag] == theirs[*flag]);
    (updated_twice && newer && same_use).then_some(ours).ok_or(())
}

fn keys(object: &Object) -> Vec<String> {
    object.keys().cloned().collect()
}

pub(super) fn merge(texts: [&str; 3]) -> Result<String, String> {
    let [Some(base), Some(ours), Some(theirs)] = texts.map(Lock::parse) else { return Err(UNREADABLE.into()) };
    let top = [&base, &ours, &theirs].map(|lock| Some(lock.top.clone().into()));
    let [before, our_top, their_top] = top;
    let top = three_way(&mut Vec::new(), before, our_top, their_top).map_err(|()| undecided("the project"))?;
    let Some(Value::Object(top)) = top else { return Err(UNREADABLE.into()) };
    let mut merged = Lock { top, packages: Object::new() };
    for path in merged_order(&keys(&ours.packages), &keys(&theirs.packages)) {
        let of = |lock: &Lock| lock.packages.get(&path).cloned();
        let both = |base, ours, theirs| both_changed(&path, base, ours, theirs);
        let name = if path.is_empty() { "the project" } else { &path };
        let package = merge_one(of(&base), of(&ours), of(&theirs), both).map_err(|()| undecided(name))?;
        merged.packages.extend(package.map(|package| (path.clone(), package)));
    }
    let [links, our_links, their_links] = [merged.links(), ours.links(), theirs.links()];
    Links::verify(&links, &our_links, &their_links)?;
    let known: BTreeSet<_> = ours.unused(&our_links).union(&theirs.unused(&their_links)).cloned().collect();
    if let Some(path) = merged.unused(&links).difference(&known).next() {
        return Err(format!("nothing needs '{path}' any more, and npm must decide what goes with it"));
    }
    let Lock { mut top, packages } = merged;
    top.insert(PACKAGES.into(), packages.into());
    render(&top.into(), texts[1]).ok_or_else(|| UNREADABLE.into())
}

#[cfg(test)]
mod tests {
    use carrier_core::json;

    use super::*;

    fn write(value: Value) -> String {
        render(&value, "{\n  \"").unwrap() + "\n"
    }

    /// `(name, range, version, dependencies)`; no range: not asked for by the project.
    fn lock(packages: &[(&str, &str, &str, Value)]) -> String {
        let asked: Object = packages.iter().filter(|p| !p.1.is_empty()).map(|p| (p.0.into(), p.1.into())).collect();
        let mut all =
            Object::from_iter([(String::new(), json!({"name": "app", "version": "1.0.0", "dependencies": asked}))]);
        for (name, _, version, needs) in packages {
            let mut package = json!({"version": version, "resolved": format!("https://r/{name}-{version}.tgz"), "integrity": version});
            if !needs.is_null() {
                package["dependencies"] = needs.clone();
            }
            all.insert(format!("node_modules/{name}"), package);
        }
        write(json!({"name": "app", "version": "1.0.0", "lockfileVersion": 3, "requires": true, "packages": all}))
    }

    fn merged(texts: [&String; 3]) -> Result<String, String> {
        merge(texts.map(String::as_str))
    }

    #[test]
    fn updates_of_different_packages_are_combined() {
        let with = |a: [&'static str; 2], b: [&'static str; 2]| {
            lock(&[("a", a[0], a[1], json!(null)), ("b", b[0], b[1], json!(null))])
        };
        let (old, new) = (["^1.0.0", "1.0.0"], ["^1.1.0", "1.1.0"]);
        assert_eq!(merged([&with(old, old), &with(new, old), &with(old, new)]), Ok(with(new, new)));
        let (newer, both) = (["^1.2.0", "1.2.0"], ["^1.1.0", "1.1.0"]);
        assert_eq!(merged([&with(old, old), &with(newer, old), &with(both, old)]), Ok(with(newer, old)));
        assert!(merged([&with(old, old), &with(both, old), &with(newer, old)]).is_err());
    }

    #[test]
    fn combinations_nobody_resolved_are_reported() {
        let with = |a: &'static str, user: &'static str| {
            lock(&[("a", "", a, json!(null)), ("user", "^1.0.0", user, json!({"a": "^1.0.0"}))])
        };
        let error = merged([&with("1.0.0", "1.0.0"), &with("1.1.0", "1.0.0"), &with("1.0.0", "1.1.0")]).unwrap_err();
        assert!(error.contains("node_modules/user 1.1.0") && error.contains("node_modules/a 1.1.0"), "{error}");
        // Production needs what the other side made a development package.
        let base = with("1.0.0", "1.0.0");
        let dev = base.replacen("\"integrity\": \"1.0.0\"\n", "\"integrity\": \"1.0.0\",\n      \"dev\": true\n", 1);
        assert_ne!(base, dev);
        assert!(merged([&base, &dev, &with("1.0.0", "1.1.0")]).unwrap_err().contains("dev"));
    }

    #[test]
    fn nested_packages_are_found_as_node_does() {
        let lock = Lock {
            top: Object::new(),
            packages: ["", "node_modules/a", "node_modules/b", "node_modules/a/node_modules/b", "packages/x"]
                .map(|path| (path.to_owned(), json!({})))
                .into_iter()
                .collect(),
        };
        let found = |path, name| lock.resolve(path, name).unwrap_or_default();
        assert_eq!(found("node_modules/a", "b"), "node_modules/a/node_modules/b");
        assert_eq!(found("node_modules/a/node_modules/b", "a"), "node_modules/a");
        assert_eq!(found("packages/x", "b"), "node_modules/b");
        assert_eq!(found("", "c"), "");
    }

    #[test]
    fn older_formats_are_left_alone() {
        let good = lock(&[]);
        for bad in [good.replace("\": 3", "\": 2"), good.replacen("\n  ", "\n ", 1), String::new()] {
            assert_eq!(merged([&good, &bad, &good]), Err(UNREADABLE.into()), "{bad}");
        }
    }
}
