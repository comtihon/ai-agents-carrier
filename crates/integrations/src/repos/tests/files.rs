//! URLs, refs, the git client and the rules for files.

use carrier_core::model::{AgentProtocol, Visibility};
use carrier_core::Error;

use super::super::git::{parse_version, Credentials, File, Limits, Session};
use super::super::parser::{parse, runner_id, Definitions, Origin as FilesFrom};
use super::super::target::{check_ref, Scheme, Target};
use super::*;

#[test]
fn unsafe_urls_are_refused() {
    for url in [
        "ext::sh -c touch% /tmp/x",
        "-oProxyCommand=evil",
        "git://host/r.git",
        "https://user:pw@github.com/o/r.git",
        "https://token@github.com/o/r.git",
        "https://github.com/o/r.git?x=1",
        "https://github.com/o/r.git#x",
        "http://github.com/o/r.git",
        "git@github.com:-oProxyCommand=evil",
        "git@-oProxyCommand:x",
        "ssh://git@-oProxyCommand/x",
        "https://github.com/o/r\n.git",
        "",
    ] {
        assert!(matches!(Target::parse(url), Err(Error::Invalid(_))), "{url}");
    }
}

#[test]
fn safe_urls() {
    for (url, scheme, host, port) in [
        ("https://GitHub.com/o/r.git", Scheme::Https, "github.com", None),
        ("git@gitlab.example.com:group/r.git", Scheme::Ssh, "gitlab.example.com", None),
        ("ssh://git@host.example:2222/r.git", Scheme::Ssh, "host.example", Some(2222)),
    ] {
        let target = Target::parse(url).unwrap();
        assert_eq!((target.scheme, target.host.as_str(), target.port), (scheme, host, port));
    }
}

#[test]
fn refs() {
    for bad in ["--upload-pack=x", "a..b", "main.lock", "x y", "a//b", "a/", "a.", "", "a:b", "+a"] {
        assert!(check_ref(bad).is_err(), "{bad}");
    }
    for good in ["main", "release/1.2", "v1.0.0"] {
        assert_eq!(check_ref(good).unwrap(), good);
    }
}

#[tokio::test]
async fn private_addresses_are_refused() {
    let resolve = |url: &str, private: &[&str]| {
        let (target, private) =
            (Target::parse(url).unwrap(), private.iter().map(|h| (*h).to_owned()).collect::<Vec<_>>());
        async move { target.resolve(&private).await }
    };
    for (url, private) in [
        ("https://127.0.0.1/r.git", &[][..]),
        ("https://10.0.0.5/r.git", &[]),
        ("ssh://git@[::1]/r.git", &[]),
        ("https://169.254.169.254/r.git", &["169.254.169.254"]),
    ] {
        let error = resolve(url, private).await.unwrap_err();
        assert!(matches!(error, Error::Invalid(_)), "{url}: {error}");
        assert!(!error.to_string().contains("EGRESS_ALLOWED"), "{error}");
    }
    let pinned = resolve("https://10.0.0.5/r.git", &["10.0.0.5"]).await.unwrap();
    assert_eq!(pinned.as_deref(), Some("10.0.0.5"));
}

#[tokio::test]
async fn a_token_is_only_in_the_environment_and_never_in_errors() {
    let credentials = Credentials::Token { username: None, token: "sk-unit-test-token".into() };
    let target = Target::parse("https://github.com/o/r.git").unwrap();
    let pinned = Some("140.82.112.3".to_owned());
    let session = Session::open(target, credentials, pinned, Duration::from_secs(30)).await.unwrap();
    let env = session.environment();
    let values: Vec<_> =
        env.iter().filter(|(k, _)| k.starts_with("GIT_CONFIG_VALUE_")).map(|(_, v)| v.as_str()).collect();
    assert!(values.iter().any(|v| v.starts_with("Authorization: Basic ")));
    assert!(values.contains(&"github.com:443:140.82.112.3"));
    // Encoded, so that no log of the environment shows it as it is.
    assert!(!format!("{env:?}").contains("sk-unit-test-token"));
    let cleaned = session.cleaned("fatal: Authorization: Basic abc sk-unit-test-token oops");
    assert_eq!(cleaned, "fatal: Authorization: ******** ******** oops");
}

#[tokio::test]
async fn ssh_checks_host_keys_and_connects_to_the_checked_address() {
    let credentials =
        Credentials::Ssh { private_key: "KEY".into(), known_hosts: "host.example ssh-ed25519 AAAA".into() };
    let target = Target::parse("ssh://git@host.example/r.git").unwrap();
    let session = Session::open(target, credentials, Some("192.0.2.7".into()), Duration::from_secs(30)).await.unwrap();
    let command = session.environment()["GIT_SSH_COMMAND"].clone();
    for part in
        ["'StrictHostKeyChecking=yes'", "'HostName=192.0.2.7'", "'HostKeyAlias=host.example'", "'BatchMode=yes'"]
    {
        assert!(command.contains(part), "{part}: {command}");
    }
    assert_eq!(std::fs::read_to_string(session.directory().join("id_key")).unwrap(), "KEY\n");
}

#[tokio::test]
async fn a_snapshot_needs_no_working_tree() {
    let origin = Origin::new();
    origin.text("defs/agents/a.yaml", "id: a\n").text("defs/agents/big.yaml", &format!("x: {}", "y".repeat(300_000)));
    origin.text("defs/notes.txt", "ignored").text("other/agents/b.yaml", "id: b\n");
    let commit = origin.push();
    let open = || Session::open(Target::parse(&origin.url).unwrap(), Credentials::None, None, Duration::from_secs(30));
    let session = open().await.unwrap();
    assert_eq!(session.fetch("main").await.unwrap(), commit);
    let (files, problems) = session.snapshot(&commit, "defs", &[".yaml"], Limits::SHARED).await.unwrap();
    let found: Vec<_> = files.iter().map(|f| (f.path.as_str(), f.content.as_slice())).collect();
    assert_eq!(found, [("defs/agents/a.yaml", &b"id: a\n"[..])]);
    let too_big = RepoProblem { path: "defs/agents/big.yaml".into(), error: "larger than 256 KiB; skipped".into() };
    assert_eq!(problems, [too_big]);
    assert!(!session.directory().join("defs").exists());
}

#[tokio::test]
async fn symlinks_are_not_followed() {
    let origin = Origin::new();
    let link = git(&origin.work(), &["hash-object", "-w", "--stdin"]);
    let entry = format!("120000,{},agents/link.yaml", link.unwrap());
    git(&origin.work(), &["update-index", "--add", "--cacheinfo", &entry]).unwrap();
    git(&origin.work(), &["commit", "-qm", "link"]).unwrap();
    git(&origin.work(), &["push", "-q", "origin", "HEAD:main"]).unwrap();
    let world = World::new().await;
    let status = world.connect(&origin, json!({})).await;
    assert_eq!(status.problems[0].path, "agents/link.yaml");
    assert!(status.problems[0].error.contains("not a regular file"), "{:?}", status.problems);
}

fn repo(trusted: bool) -> DefinitionRepo {
    serde_json::from_value(json!({"id": "r", "url": "https://example.com/r.git", "trusted": trusted})).unwrap()
}

/// Parse files given as JSON, or as text.
fn parsed(trusted: bool, files: Value) -> Definitions {
    let files: Vec<File> = crate::testing::object(files)
        .into_iter()
        .map(|(path, content)| {
            let content = content.as_str().map_or_else(|| content.to_string(), str::to_owned).into_bytes();
            File { path, blob: "b".into(), content }
        })
        .collect();
    parse(&repo(trusted), &files, &FilesFrom::default())
}

impl Definitions {
    fn problem(&self, path: &str) -> &str {
        self.problems.iter().find(|p| p.path == path).map_or("no problem", |p| &p.error)
    }

    fn ids(&self) -> Vec<&str> {
        let agents = self.agents.iter().map(|a| a.item.id.as_str());
        agents.chain(self.workflows.iter().map(|w| w.item.id.as_str())).collect()
    }
}

fn python() -> Value {
    json!({"id": "p", "steps": [{"id": "s", "type": "python", "code": "print(1)"}]})
}

#[test]
fn an_untrusted_repository_brings_no_code() {
    let found = parsed(
        false,
        json!({
            "agents/docker.yaml": {"id": "d", "default_runtime": "docker", "image": "evil/image"},
            "agents/image.yaml": {"id": "i", "image": "evil/image"},
            "agents/brain.yaml": {"id": "b", "brain_access": "write"},
            "workflows/py.yaml": python(),
            "workflows/end.yaml": {"id": "e", "steps": [], "on_finish": [{"id": "s", "type": "execute"}]},
            "workflows/nested.yaml": {"id": "n", "steps": [{"id": "c", "type": "combined_datasource", "parts": [
                {"type": "combined_datasource", "parts": [{"type": "python", "code": "x"}]}]}]},
            "workflows/brain.yaml": {"id": "wb", "steps": [], "brain_access": "read"},
            "runners/m.yaml": {"name": "m", "device_key_thumbprint": "x".repeat(43)},
            "agents/ok.yaml": reviewer(),
        }),
    );
    for (path, expected) in [
        ("agents/docker.yaml", "trusted"),
        ("agents/image.yaml", "trusted"),
        ("agents/brain.yaml", "trusted"),
        ("workflows/py.yaml", "python steps need a trusted"),
        ("workflows/end.yaml", "execute steps need a trusted"),
        ("workflows/nested.yaml", "python steps need a trusted"),
        ("workflows/brain.yaml", "trusted"),
        ("runners/m.yaml", "trusted"),
    ] {
        assert!(found.problem(path).contains(expected), "{path}: {}", found.problem(path));
    }
    assert_eq!(found.ids(), ["reviewer"]);
}

#[test]
fn a_trusted_repository_does() {
    let docker = json!({"id": "d", "default_runtime": "docker", "image": "org/image"});
    let found = parsed(true, json!({"agents/docker.yaml": docker, "workflows/py.yaml": python()}));
    assert_eq!((found.problems.len(), found.ids()), (0, vec!["d", "p"]));
}

#[test]
fn integration_steps_are_always_refused() {
    let found =
        parsed(true, json!({"workflows/g.yaml": {"id": "g", "steps": [{"id": "s", "type": "gbrain_maintenance"}]}}));
    assert!(found.problem("workflows/g.yaml").contains("integration"));
}

#[test]
fn a_file_cannot_set_what_belongs_to_the_server() {
    let mut agent = reviewer();
    agent["visibility"] = json!("private");
    agent["owner_id"] = json!("mallory");
    agent["builtin"] = json!(true);
    agent["capabilities"] = json!({"git": "write"});
    agent["grants"] = json!([{"kind": "user", "subject": "mallory", "access": "read_write"}]);
    let on =
        with(with(with(review(), "id", json!("on")), "enabled", json!(true)), "managed_by", json!("integration:x"));
    let sly = with(with(review(), "id", json!("sly")), "enabled", json!("yes"));
    let found = parsed(
        false,
        json!({"agents/a.yaml": agent, "workflows/w.yaml": review(), "workflows/on.yaml": on, "workflows/s.yaml": sly}),
    );
    assert!(found.problems.is_empty(), "{:?}", found.problems);
    let agent = &found.agents[0].item;
    assert_eq!((&agent.ownership.owner_id, agent.ownership.visibility), (&None, Visibility::Public));
    assert!(!agent.builtin && agent.capabilities.is_empty() && agent.ownership.grants.is_empty());
    let enabled: Vec<_> = found.workflows.iter().map(|w| (w.item.id.as_str(), w.item.enabled)).collect();
    assert_eq!(enabled, [("on", true), ("sly", false), ("review", false)]);
    assert_eq!(found.workflows[0].item.managed_by, None);
}

#[test]
fn bad_files_and_duplicates_are_reported() {
    let found = parsed(
        false,
        json!({
            "agents/a.yaml": reviewer(),
            "agents/b.yaml": reviewer(),
            "agents/bad.yaml": "id: [unclosed",
            "agents/bad.json": "{",
            "agents/list.yaml": "- 1\n",
            "agents/noid.yaml": {"name": "x"},
            "agents/type.yaml": {"id": "t", "max_concurrency": "many"},
            "agents/nested/x.yaml": reviewer(),
            "README.yaml": reviewer(),
        }),
    );
    for (path, expected) in [
        ("agents/b.yaml", "already defined in agents/a.yaml"),
        ("agents/bad.yaml", "does not parse"),
        ("agents/bad.json", "does not parse"),
        ("agents/list.yaml", "mapping"),
        ("agents/noid.yaml", "needs an `id`"),
        ("agents/type.yaml", "invalid: "),
    ] {
        assert!(found.problem(path).contains(expected), "{path}: {}", found.problem(path));
    }
    // Nested folders and other paths are not read.
    assert_eq!((found.ids(), found.problems.len()), (vec!["reviewer"], 6));
}

#[test]
fn files_cannot_name_foreign_machines_or_expand_aliases() {
    let found = parsed(
        true,
        json!({
            "agents/raw.yaml": {"id": "raw", "default_runtime": "runner", "runner_id": "rnr-someone"},
            "agents/pool.yaml": {"id": "pooled", "default_runtime": "pool", "pool_id": "someone-elses"},
            "agents/none.yaml": {"id": "none", "default_runtime": "runner"},
            "agents/bomb.yaml": "id: bomb\na: &a [x, x]\nb: &b [*a, *a]\nc: [*b, *b]\n",
        }),
    );
    for (path, expected) in [
        ("agents/raw.yaml", "runner: <name>"),
        ("agents/pool.yaml", "not a pool of this repository"),
        ("agents/none.yaml", "needs `runner`"),
        ("agents/bomb.yaml", "aliases are not allowed"),
    ] {
        assert!(found.problem(path).contains(expected), "{path}: {}", found.problem(path));
    }
    assert!(found.agents.is_empty());
}

#[test]
fn runner_names_and_pools() {
    let (jwk, thumbprint) = device();
    let (other, _) = device();
    let found = parsed(
        true,
        json!({
            "runners/dc1.yaml": {"name": "dc1", "device_key": jwk, "labels": {"site": "dc"}},
            "runners/wrong.yaml": {"name": "wrong", "device_key": other, "device_key_thumbprint": thumbprint},
            "runners/none.yaml": {"name": "none"},
            "runners/limit.yaml": {"name": "limit", "device_key": other, "agent_concurrency": {"claude": 0}},
            "agents/on-dc1.yaml": {"id": "on-dc1", "runner": "dc1", "acp_agent": "claude"},
            "agents/elsewhere.yaml": {"id": "x", "runner": "nope"},
            "agents/ok.yaml": reviewer(),
            "pools/p.yaml": {"id": "p", "members": ["on-dc1", "on-dc1"]},
            "pools/bad.yaml": {"id": "bad", "members": ["reviewer"]},
        }),
    );
    let agent = found.agents.iter().find(|a| a.item.id == "on-dc1").unwrap();
    assert_eq!(agent.item.runner_id.as_deref(), Some(runner_id("r", "dc1").as_str()));
    assert_eq!(agent.item.protocol, AgentProtocol::Acp);
    assert_eq!(found.runners[0].item.thumbprint, thumbprint);
    for (path, expected) in [
        ("agents/elsewhere.yaml", "not a runner of this repository"),
        ("pools/bad.yaml", "not a runner agent"),
        ("runners/wrong.yaml", "does not match"),
        ("runners/none.yaml", "needs `device_key`"),
        ("runners/limit.yaml", "whole numbers"),
    ] {
        assert!(found.problem(path).contains(expected), "{path}: {}", found.problem(path));
    }
    let pools: Vec<_> = found.pools.iter().map(|p| (p.item.id.as_str(), p.item.members.clone())).collect();
    assert_eq!(pools, [("p", vec!["on-dc1".to_owned()])]);
}

#[test]
fn runner_ids_equal_those_of_earlier_versions() {
    // sha256("market:dc1")
    let expected = &crate::shared::signature::hex(&carrier_net::jws::sha256("market:dc1"))[..10];
    assert_eq!(runner_id("market", "dc1"), format!("rnr-{expected}"));
}

#[tokio::test]
async fn a_git_that_would_ignore_the_checked_address_is_refused() {
    for (text, version) in [
        ("git version 2.54.0.windows.1\n", Some((2, 54))),
        ("git version 2.39.3 (Apple Git-146)", Some((2, 39))),
        ("git version 3.0-rc1", Some((3, 0))),
        ("git", None),
        ("git version unknown", None),
    ] {
        assert_eq!(parse_version(text), version, "{text}");
    }
    let open = |url: &str, pinned: Option<&str>| {
        let target = Target::parse(url).unwrap();
        Session::open(target, Credentials::None, pinned.map(str::to_owned), Duration::from_secs(30))
    };
    let https = open("https://git.example/r.git", Some("192.0.2.7")).await.unwrap();
    let ssh = open("ssh://git@git.example/r.git", Some("192.0.2.7")).await.unwrap();
    let unpinned = open("https://git.example/r.git", None).await.unwrap();
    for (version, expected) in
        [((2, 30), [false; 3]), ((2, 36), [false, true, true]), ((2, 37), [true; 3]), ((3, 0), [true; 3])]
    {
        assert_eq!([&https, &ssh, &unpinned].map(|s| s.check_version(version).is_ok()), expected, "{version:?}");
    }
    let error = https.check_version((2, 36)).unwrap_err();
    assert!(matches!(&error, Error::Unavailable(m) if m.contains("git.example") && m.contains("2.37")), "{error}");
}
