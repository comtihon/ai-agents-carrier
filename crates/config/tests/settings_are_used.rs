//! A setting nobody reads looks configured and does nothing. This compares the
//! source of the settings with the source of the server and with the docs.

#![allow(clippy::unwrap_used, clippy::panic)]

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use regex::Regex;

struct Setting {
    /// The field of `Settings` that holds the group, and the group's type.
    group: String,
    kind: String,
    field: String,
    variable: String,
}

fn regex(pattern: &str) -> Regex {
    Regex::new(pattern).unwrap()
}

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn sources(dir: &str, extension: &str) -> Vec<String> {
    fn collect(dir: &Path, extension: &str, found: &mut Vec<String>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                collect(&path, extension, found);
            } else if path.extension().is_some_and(|e| e == extension) && !path.ends_with("tests.rs") {
                found.push(std::fs::read_to_string(&path).unwrap().replace("\r\n", "\n"));
            }
        }
    }
    let mut found = Vec::new();
    collect(&root().join(dir), extension, &mut found);
    found
}

fn code(dir: &str) -> Vec<String> {
    let comments = regex(r"(?m)^\s*//.*$");
    sources(dir, "rs").iter().map(|source| comments.replace_all(source, "").into_owned()).collect()
}

fn settings(config: &[String]) -> Vec<Setting> {
    let groups = config.iter().find_map(|s| s.split_once("\ngroups! {\n")).unwrap().1;
    let groups = groups.split_once("\n}").unwrap().0;
    let groups: Vec<(String, String)> =
        regex(r"(\w+): (\w+),").captures_iter(groups).map(|c| (c[2].to_owned(), c[1].to_owned())).collect();
    let head = regex(r"(?m)^    (\w+) \{$");
    let field = regex(r#"(?m)^        (\w+): [^=]+= \w+\(\s*"([A-Z0-9_]+)""#);
    let mut found = Vec::new();
    for block in config.iter().flat_map(|s| s.split("\nsettings! {\n").skip(1)) {
        let block = block.split_once("\n}\n").unwrap().0;
        let kind = head.captures(block).unwrap()[1].to_owned();
        let group = groups.iter().find(|(k, _)| *k == kind).unwrap_or_else(|| panic!("{kind} is in no group"));
        found.extend(field.captures_iter(block).map(|c| Setting {
            group: group.1.clone(),
            kind: kind.clone(),
            field: c[1].to_owned(),
            variable: c[2].to_owned(),
        }));
    }
    found
}

/// Whether `source` reads the field: `group.field`, or `x.field` where `x` was
/// declared as the group.
fn reads(source: &str, setting: &Setting) -> bool {
    let Setting { group, kind, field, .. } = setting;
    // Cheap, and true of nearly every pair.
    if !source.contains(field.as_str()) || !source.contains(group.as_str()) && !source.contains(kind.as_str()) {
        return false;
    }
    let reads = |name: &str| regex(&format!(r"\b{name}\s*\.\s*{field}\b")).is_match(source);
    let named = [
        // `let x = &settings.group;` and `let (x, y) = (&settings.group, ..);`
        format!(r"\blet (\w+) = &?[\w.]*\b{group};"),
        format!(r"\blet \((\w+), [^)]*\) = \(&?[\w.]*\b{group},"),
        format!(r"\blet \(\w+, (\w+)\) = \([^,]*, &?[\w.]*\b{group}\);"),
        // `let x = Group::read(..)` and `x: &Group`
        format!(r"\blet (\w+) = {kind}::read\("),
        format!(r"\b(\w+): &(?:\w+::)*{kind}\b"),
    ];
    // `let Group { field, .. } = `
    let taken = format!(r"\b{kind} \{{[^}}]*\b{field}\b[^}}]*\}} =");
    reads(group)
        || regex(&taken).is_match(source)
        || named.iter().any(|pattern| regex(pattern).captures_iter(source).any(|c| reads(&c[1])))
}

struct Method {
    name: String,
    body: String,
    /// The type it belongs to.
    of: String,
}

fn methods(config: &[String]) -> Vec<Method> {
    let implementation = regex(r"(?m)^impl(?:<[^>]*>)? (\w+)");
    let start = regex(r"(?m)^    (?:pub )?(?:async )?fn (\w+)");
    let mut found = Vec::new();
    for source in config {
        for c in implementation.captures_iter(source) {
            let block = &source[c.get(0).unwrap().start()..];
            let block = block.split_once("\n}\n").map_or(block, |(block, _)| block);
            for method in start.captures_iter(block) {
                let rest = &block[method.get(0).unwrap().start()..];
                let body = rest.split_once("\n    }\n").map_or(rest, |(body, _)| body);
                found.push(Method { name: method[1].to_owned(), body: body.to_owned(), of: c[1].to_owned() });
            }
        }
    }
    found
}

#[test]
fn every_setting_has_an_effect() {
    let (config, mut server) = (code("crates/config/src"), code("crates/server/src"));
    // Reads its own settings while it resolves secrets.
    server.push(std::fs::read_to_string(root().join("crates/config/src/secrets.rs")).unwrap());
    let settings = settings(&config);
    assert!(settings.len() > 150, "only {} settings were found: this test no longer reads them", settings.len());

    // Methods the server calls, and what those call.
    let methods = methods(&config);
    let mut called: BTreeSet<&str> = BTreeSet::new();
    loop {
        let bodies = methods.iter().filter(|m| called.contains(m.name.as_str())).map(|m| &m.body);
        let callers: Vec<&String> = server.iter().chain(bodies).collect();
        let is_called = |name: &str| {
            let calls = [format!(".{name}("), format!("::{name}(")];
            callers.iter().any(|source| calls.iter().any(|call| source.contains(call)))
        };
        let names = methods.iter().map(|m| m.name.as_str());
        let more: Vec<&str> = names.filter(|name| !called.contains(name) && is_called(name)).collect();
        if more.is_empty() {
            break;
        }
        called.extend(more);
    }
    let read_by_method = |setting: &Setting| {
        let own = regex(&format!(r"\bself\s*\.\s*{}\b", setting.field));
        methods
            .iter()
            .filter(|m| called.contains(m.name.as_str()))
            .any(|m| reads(&m.body, setting) || m.of == setting.kind && own.is_match(&m.body))
    };
    let unused: Vec<String> = settings
        .iter()
        .filter(|setting| !server.iter().any(|source| reads(source, setting)) && !read_by_method(setting))
        .map(|setting| format!("{} ({}.{})", setting.variable, setting.group, setting.field))
        .collect();
    assert!(unused.is_empty(), "read but without effect; use them or move them to unused.rs: {unused:#?}");
}

#[test]
fn every_setting_is_documented_and_every_documented_one_exists() {
    let config = code("crates/config/src");
    let docs = sources("docs", "md").concat();
    let quoted = |name: &str| docs.contains(&format!("`{name}`")) || docs.contains(&format!("`{name}="));
    let missing: Vec<String> =
        settings(&config).into_iter().map(|setting| setting.variable).filter(|name| !quoted(name)).collect();
    assert!(missing.is_empty(), "missing in docs/configuration.md: {missing:#?}");

    let page = std::fs::read_to_string(root().join("docs/configuration.md")).unwrap();
    // `RUST_LOG` is read where the log is set up.
    let known = |name: &str| {
        name == "RUST_LOG" || config.iter().any(|source| source.contains(&format!("\"{name}\"")))
    };
    let rows = regex(r"(?m)^\| `([A-Z][A-Z0-9_]+)` \|");
    let unknown: Vec<String> =
        rows.captures_iter(&page).map(|c| c[1].to_owned()).filter(|name| name != "AWS" && !known(name)).collect();
    assert!(unknown.is_empty(), "documented in docs/configuration.md but read by nobody: {unknown:#?}");
}
