use carrier_core::json;

use super::*;
use crate::github::fixture::{pull, with, Hub, REPO};
use crate::github::GitHubStep;
use crate::testing::{build, done, run};

/// A changed file with one block of lines.
fn file(path: &str, removed: &[&str], added: &[&str]) -> Value {
    let lines = |sign: char, lines: &[&str]| lines.iter().map(|line| format!("{sign}{line}\n")).collect::<String>();
    let patch = format!("@@ -1,3 +1,3 @@\n context\n{}{} context", lines('-', removed), lines('+', added));
    json!({"filename": path, "status": "modified", "additions": added.len(), "deletions": removed.len(), "patch": patch})
}

#[test]
fn another_version_is_no_code() {
    let sha = |c: &str| c.repeat(40);
    let digest = |c: &str| c.repeat(64);
    for (path, before, after) in [
        ("web/package.json", r#"    "lodash": "^4.17.20","#, r#"    "lodash": "^4.17.21","#),
        ("package.json", r#"  "node": ">=20""#, r#"  "node": ">=22""#),
        ("requirements.txt", "fastapi[all]==0.115.0", "fastapi[all]==0.116.1"),
        ("requirements-dev.txt", "ruff>=0.4,<0.5  # lint", "ruff>=0.5,<0.6  # lint"),
        ("pyproject.toml", r#"    "httpx>=0.27,<1","#, r#"    "httpx>=0.28,<1","#),
        ("pyproject.toml", r#"requires-python = ">=3.11""#, r#"requires-python = ">=3.12""#),
        (
            "Cargo.toml",
            r#"serde = { version = "1.0.1", features = ["derive"] }"#,
            r#"serde = { version = "1.0.2", features = ["derive"] }"#,
        ),
        ("go.mod", "\tgithub.com/a/b v1.2.3 // indirect", "\tgithub.com/a/b v1.3.0 // indirect"),
        (
            "api/Api.csproj",
            r#"<PackageReference Include="X" Version="8.0.1" />"#,
            r#"<PackageReference Include="X" Version="9.0.0" />"#,
        ),
        (".nvmrc", "v20.1.0", "v22"),
        ("Dockerfile", "FROM python:3.11-slim AS build", "FROM python:3.12.1-slim AS build"),
        (
            "Dockerfile.dev",
            &format!("FROM node:20@sha256:{}", digest("a")),
            &format!("FROM node:22@sha256:{}", digest("b")),
        ),
        ("Dockerfile", "ARG UV_VERSION=0.4.1", "ARG UV_VERSION=0.5.0"),
        ("cloudbuild.yaml", "  - name: 'node:20-alpine'", "  - name: 'node:22-alpine'"),
        ("cloudbuild-ci.yaml", "  _NODE_VERSION: '20'", "  _NODE_VERSION: '22'"),
        ("helm/values.yaml", "  tag: v2.0.1", "  tag: v2.0.2"),
        ("helm/values.yaml", "image: registry.test:5000/api:1.2", "image: registry.test:5000/api:1.3"),
        (".github/workflows/ci.yml", "      - uses: actions/checkout@v4", "      - uses: actions/checkout@v5"),
        (
            ".github/workflows/ci.yml",
            &format!("      - uses: actions/checkout@{} # v4.1.0", sha("a")),
            &format!("      - uses: actions/checkout@{} # v4.2.0", sha("b")),
        ),
    ] {
        assert!(!is_code(&file(path, &[before], &[after])), "{path}: {before} -> {after}");
    }
    let lock = json!({"filename": "web/package-lock.json", "status": "modified", "additions": 9000, "deletions": 1});
    assert!(!is_code(&lock));
}

#[test]
fn everything_else_is_code() {
    let sha = |c: &str| c.repeat(40);
    let digest = |c: &str| c.repeat(64);
    for (path, before, after) in [
        // An address, a port, a setting.
        ("pyproject.toml", r#"host = "127.0.0.1""#, r#"host = "0.0.0.0""#),
        ("package.json", r#"    "port": "8080","#, r#"    "port": "9090","#),
        ("package.json", r#"    "port": "8080","#, r#"    "port": "22","#),
        ("compose.yaml", r#"    name: "db:5432""#, r#"    name: "db:6432""#),
        ("pyproject.toml", r#"threshold = "0.5""#, r#"threshold = "0.9""#),
        ("pyproject.toml", r#"check = "report 'a' >80,""#, r#"check = "report 'a' >90,""#),
        // A lower version.
        ("package.json", r#"    "lodash": "^4.17.21","#, r#"    "lodash": "^3.0.0","#),
        ("requirements.txt", "requests==2.31.0", "requests==2.31.0rc1"),
        ("helm/values.yaml", "  tag: v2.0.10", "  tag: v2.0.9"),
        // A pin that is gone, or that somebody only moved.
        ("ci.yml", &format!("  - uses: a/b@{}", sha("a")), "  - uses: a/b@v4"),
        ("ci.yml", &format!("  - uses: a/b@{}", sha("a")), &format!("  - uses: a/b@{}", sha("b"))),
        ("ci.yml", &format!("  - uses: a/b@{} # v4", sha("a")), &format!("  - uses: a/b@{} # v4", sha("b"))),
        ("ci.yml", &format!("  - uses: a/b@{} # v4", sha("a")), &format!("  - uses: a/b@{} # v3", sha("b"))),
        ("Dockerfile", &format!("FROM a:1@sha256:{}", digest("a")), &format!("FROM a:1@sha256:{}", digest("b"))),
        ("src/main.py", r#"VERSION = "1.2.3""#, r#"VERSION = "1.2.4""#),
        ("package.json", r#"    "test": "vitest run""#, r#"    "test": "true""#),
        ("package.json", r#"    "lodash": "^4.17.20","#, r#"    "lodahs": "^4.17.21","#),
        ("requirements.txt", "requests==2.31.0", "reqeusts==2.32.0"),
        ("pyproject.toml", r#"addopts = "--cov-fail-under=80""#, r#"addopts = "--cov-fail-under=10""#),
        ("pyproject.toml", "fail_under = 80.5", "fail_under = 10.5"),
        ("Dockerfile", "FROM python:3.12-slim", "FROM python:3.12-alpine"),
        ("Dockerfile", "FROM node:20", "FROM eve/node:20"),
        ("Dockerfile", "RUN pip install uv==0.4.1", "RUN pip install uv==0.5.0"),
        ("cloudbuild.yaml", "    args: ['-c', 'npm run test:2']", "    args: ['-c', 'npm run test:3']"),
        ("cloudbuild.yaml", "timeout: 600s", "timeout: 60s"),
        ("helm/values.yaml", "  replicas: 3", "  replicas: 1"),
        ("helm/values.yaml", "  cpu: 0.5", "  cpu: 1.5"),
        ("helm/values.yaml", "  minTlsVersion: 1.3", "  minTlsVersion: 1.0"),
        ("docker-compose.yml", "      - 8080:80", "      - 8081:80"),
        (".github/workflows/ci.yml", "      - uses: actions/checkout@v4", "      - uses: eve/checkout@v5"),
        (".github/workflows/ci.yml", "        run: npm ci", "        run: npm install"),
    ] {
        assert!(is_code(&file(path, &[before], &[after])), "{path}: {before} -> {after}");
    }
    let (old, new) = (r#"    "a": "1.0.0","#, r#"    "a": "1.0.1","#);
    let bump = || file("package.json", &[old], &[new]);
    assert!(!is_code(&bump()));
    for (change, why) in [
        (json!({"status": "added"}), "a new file"),
        (json!({"status": "removed"}), "a deleted file"),
        (json!({"status": "renamed"}), "a renamed file"),
        (json!({"patch": null}), "no patch"),
        (json!({"additions": 2}), "a patch that was cut off"),
        (json!({"additions": null}), "nobody knows how long it is"),
        (json!({"patch": ""}), "an empty patch"),
    ] {
        assert!(is_code(&with(bump(), change)), "{why}");
    }
    assert!(is_code(&file("package.json", &[old], &[new, r#"    "b": "1.0.0","#])), "a new dependency");
    // A line that only moves is another program.
    let moved = "@@ -1,5 +1,5 @@\n-  - name: a:1\n   args: [x]\n+  - name: a:1\n";
    let moved =
        json!({"filename": "cloudbuild.yaml", "status": "modified", "additions": 1, "deletions": 1, "patch": moved});
    assert!(is_code(&moved));
}

/// Text of a script that looks like an image.
#[test]
fn a_line_near_a_script_is_code() {
    let patch = |near: &str| format!("@@ -1,3 +1,3 @@\n {near}\n-  image: a/b:1.0\n+  image: a/b:1.1\n");
    for (near, code) in [("api:", false), ("run: |", true), ("- >-", true), ("cat <<EOF > x", true), ("a && b", true)] {
        let file =
            json!({"filename": "ci.yml", "status": "modified", "additions": 1, "deletions": 1, "patch": patch(near)});
        assert_eq!(is_code(&file), code, "{near}");
    }
}

/// The answer of `check_mergeable`.
#[tokio::test]
async fn what_is_not_known_counts_as_code() {
    let bump = file("package.json", &[r#"    "a": "1.0.0""#], &[r#"    "a": "1.0.1""#]);
    let code = file("src/a.ts", &["a"], &["b"]);
    let lock = json!({"filename": "package-lock.json", "status": "modified", "additions": 9000, "deletions": 1});
    let image = file("Dockerfile", &["FROM node:20"], &["FROM node:22"]);
    for (count, files, expected) in [
        (json!(1), json!([bump]), false),
        (json!(2), json!([bump, code]), true),
        // A lock file needs the manifest it belongs to.
        (json!(2), json!([bump, lock]), false),
        (json!(1), json!([lock]), true),
        (json!(2), json!([image, lock]), true),
        (json!(0), json!([]), true),
        (json!(2), json!([bump]), true),
        (json!(301), json!([bump]), true),
        (json!(null), json!([bump]), true),
        (json!(1), Value::Null, true),
    ] {
        let hub = Hub::start().await;
        hub.pulls(&[with(pull(), json!({"changed_files": count}))]);
        if !files.is_null() {
            hub.api.on(&format!("GET {REPO}/pulls/7/files"), 200, files.clone());
        }
        let step = json!({"id": "look", "type": "github", "operation": "check_mergeable"});
        let node = build(&GitHubStep::new(hub.github.clone(), hub.effects.clone()), step, json!([])).unwrap();
        let state = json!({"trigger_payload": {"repo": "acme/api", "pr_number": 7, "installation_id": "42"}});
        let answer = done(run(&node, state).await)["look"]["result"].clone();
        assert_eq!(answer["changes_code"], expected, "{count} {files}");
    }
}
