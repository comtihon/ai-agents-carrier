use std::sync::Arc;
use std::time::Duration;

use carrier_core::model::{Caller, TeamRole};
use carrier_core::{json, Error, Object, Value};
use carrier_store::MemoryStore;
use chrono::Utc;

use super::*;
use crate::directory::Directory;
use crate::policy::{AuthorizationPolicy, PolicyConfig};
use crate::testing::{api_key, directory, skip, super_admin, user};

const TIMEOUT: Duration = Duration::from_secs(5);

/// `groups` become roles, `department` a team, `lead` its administrator.
/// `run` differs with every run.
const SCRIPT: &str = r#"
function onLogin(ctx) {
  const c = ctx.claims;
  if (c.mode === "throw") throw new Error("broken on purpose");
  if (c.mode === "invalid") return { roles: "staff" };
  const out = { name: c.display || "run " + Math.random() };
  if (c.groups) out.roles = c.groups;
  if (c.department === "") out.team = null;
  else if (c.department) out.team = { name: c.department, role: c.lead ? "admin" : "member" };
  return out;
}"#;

fn engine(timeout: Duration) -> ScriptEngine {
    ScriptEngine::new(timeout, None)
}

async fn run(body: &str) -> Result<LoginDecision, String> {
    run_with(body, &json!({})).await
}

async fn run_with(body: &str, ctx: &Value) -> Result<LoginDecision, String> {
    let source = format!("function onLogin(ctx) {{ {body} }}");
    LoginScript::load(&source, &engine(TIMEOUT), "script").await.unwrap().run(ctx).await
}

fn set(roles: &[&str]) -> Option<std::collections::BTreeSet<String>> {
    Some(roles.iter().map(|r| (*r).to_owned()).collect())
}

#[tokio::test]
async fn a_script_maps_claims_to_roles_profile_and_team() {
    let ctx = json!({
        "claims": {"groups": ["eng", "ops"], "email": "ü\u{2028}\"'`${x}__CTX__"},
        "user": null, "teams": [{"id": "t1", "name": "Eng"}],
    });
    let body = r#"return {
        roles: ctx.claims.groups.map(g => "carrier-" + g),
        name: "User One", email: ctx.claims.email, team: { name: ctx.teams[0].name, role: "admin" },
    };"#;
    let expected = LoginDecision {
        roles: set(&["carrier-eng", "carrier-ops"]),
        name: Some("User One".into()),
        email: Some("ü\u{2028}\"'`${x}__CTX__".into()),
        team: TeamDecision::Assign(TeamRef::Name("Eng".into()), TeamRole::Admin),
    };
    assert_eq!(run_with(body, &ctx).await.unwrap(), expected);
}

#[tokio::test]
async fn what_is_left_out_stays() {
    for body in ["return;", "return null;", "return {};", "", "return { roles: null, name: null, email: null };"] {
        assert_eq!(run(body).await.unwrap(), LoginDecision::default(), "{body}");
    }
    assert_eq!(run("return { team: null };").await.unwrap().team, TeamDecision::Clear);
    assert_eq!(run("return { roles: [] };").await.unwrap().roles, set(&[]));
    let by_id = run("return { team: { id: 't1' } };").await.unwrap().team;
    assert_eq!(by_id, TeamDecision::Assign(TeamRef::Id("t1".into()), TeamRole::Member));
}

#[tokio::test]
async fn an_invalid_result_is_rejected_whole() {
    for (result, expected) in [
        ("['a']", "must return an object"),
        ("'admin'", "must return an object"),
        ("{ role: ['a'] }", "unknown field(s) in result: role"),
        ("{ roles: 'admin' }", "array of strings"),
        ("{ roles: ['a', 1] }", "every role must be a string, got number"),
        ("{ roles: [' '] }", "must not be empty"),
        ("{ roles: Array(300).fill('a') }", "more than 256"),
        ("{ name: 42 }", "must be a string"),
        ("{ email: '' }", "must not be empty"),
        ("{ team: 'Eng' }", "object or null"),
        ("{ team: {} }", "exactly one"),
        ("{ team: { id: 'x', name: 'y' } }", "exactly one"),
        ("{ team: { name: 'Eng', role: 'owner' } }", "team.role must be one of member, admin"),
        ("{ team: { name: 'Eng', extra: 1 } }", "unknown field"),
        ("{ name: 'x'.repeat(10000) }", "longer than"),
        ("Promise.resolve({ roles: ['a'] })", "promise"),
        ("(() => {})", "not JSON-serializable"),
    ] {
        let error = run(&format!("return {result};")).await.unwrap_err();
        assert!(error.contains(expected), "{error} / {expected}");
    }
    assert_eq!(run("throw new Error('boom');").await.unwrap_err(), "boom");
}

#[tokio::test]
async fn a_script_has_nothing_but_the_language_and_starts_afresh() {
    let body = "return { roles: [typeof fetch, typeof require, typeof process, typeof setTimeout, typeof console] };";
    assert_eq!(run(body).await.unwrap().roles, set(&["undefined"]));
    let counter = "var seen = 0; function onLogin() { seen += 1; return { name: 'run ' + seen }; }";
    let script = LoginScript::load(counter, &engine(TIMEOUT), "script").await.unwrap();
    for _ in 0..2 {
        assert_eq!(script.run(&json!({})).await.unwrap().name.as_deref(), Some("run 1"));
    }
}

#[tokio::test]
async fn a_runaway_script_is_stopped() {
    for body in [
        "while (true) {}",
        "const f = () => f(); return f();",
        "for (;;) [1, 2, 3].map(x => x);",
        "for (;;) { try { throw 1; } catch (e) {} }",
    ] {
        let source = format!("function onLogin(ctx) {{ {body} }}");
        let script = LoginScript::load(&source, &engine(Duration::from_millis(100)), "script").await.unwrap();
        let started = std::time::Instant::now();
        assert!(script.run(&json!({})).await.is_err(), "{body}");
        assert!(started.elapsed() < Duration::from_secs(2), "{body}");
    }
}

#[tokio::test]
async fn a_script_that_cannot_work_is_not_loaded() {
    for (source, expected) in [
        ("  ", "script is empty"),
        ("function onLogin(", "script failed to load"),
        ("throw new Error('early')", "script failed to load: early"),
        ("const x = 1;", "script does not define a function onLogin(ctx)"),
        ("var onLogin = 5;", "script does not define a function onLogin(ctx)"),
    ] {
        match LoginScript::load(source, &engine(TIMEOUT), "script").await {
            Err(Error::BadRequest(why)) => assert!(why.starts_with(expected), "{why}"),
            other => panic!("{other:?}"),
        }
    }
}

struct Setup {
    store: MemoryStore,
    directory: Arc<Directory>,
}

impl Setup {
    fn new() -> Self {
        let store = MemoryStore::new();
        Self { directory: directory(&store), store }
    }

    /// A replica. `script`: set by the deployment.
    async fn service(&self, script: Option<&str>) -> LoginService {
        let names = |names: &[&str]| names.iter().map(|n| (*n).to_owned()).collect::<Vec<_>>();
        let policy = AuthorizationPolicy::new(&PolicyConfig {
            enforce: true,
            access: names(&["staff"]),
            read: names(&["staff"]),
            admin: names(&["ops"]),
            super_admin: names(&["platform"]),
            deny: names(&["customer"]),
            ..PolicyConfig::default()
        });
        let config = LoginConfig { script: script.map(str::to_owned), timeout: TIMEOUT, worker: None };
        let scripts = LoginScriptStore::new(Arc::new(self.store.repository()));
        LoginService::new(config, Some(scripts), Some(self.directory.clone()), Arc::new(policy)).await.unwrap()
    }
}

fn claims(extra: Value) -> Object {
    let mut claims = json!({"sub": "u1", "exp": Utc::now().timestamp() + 3600}).as_object().unwrap().clone();
    claims.extend(extra.as_object().unwrap().clone());
    claims
}

async fn name(service: &LoginService, token: &str, claims: &Object) -> String {
    service.decide(token, claims).await.unwrap().name.clone().unwrap()
}

#[tokio::test]
async fn the_script_runs_once_per_token() {
    let service = Setup::new().service(Some(SCRIPT)).await;
    let mut claims = claims(json!({"groups": ["staff"], "department": "Data"}));
    let (a, b, c) =
        tokio::join!(name(&service, "t1", &claims), name(&service, "t1", &claims), name(&service, "t1", &claims));
    assert!(a == b && b == c, "concurrent requests share one run");
    assert_eq!(name(&service, "t1", &claims).await, a);
    assert_ne!(name(&service, "t2", &claims).await, a);
    assert_eq!(service.directory.as_ref().unwrap().teams().await.unwrap().len(), 1);

    // As long as the token lives.
    claims.insert("exp".into(), (Utc::now().timestamp() + 60).into());
    let first = name(&service, "t3", &claims).await;
    skip(Duration::from_secs(50)).await;
    assert_eq!(name(&service, "t3", &claims).await, first);
    skip(Duration::from_secs(11)).await;
    assert_ne!(name(&service, "t3", &claims).await, first);
}

#[tokio::test]
async fn team_and_profile_are_stored() {
    let setup = Setup::new();
    let service = setup.service(Some(SCRIPT)).await;
    let of = |sub: &'static str| {
        let directory = setup.directory.clone();
        async move { directory.user(sub).await.unwrap() }
    };
    let lead = claims(json!({"sub": "ann", "groups": ["staff"], "department": "Data", "lead": 1, "display": "Ann"}));
    service.decide("a", &lead).await.unwrap();
    service.decide("b", &claims(json!({"sub": "bob", "groups": ["staff"], "department": "Data"}))).await.unwrap();
    let team = setup.directory.teams().await.unwrap().remove(0);
    let ann = of("ann").await.unwrap();
    assert_eq!((ann.membership(), ann.name.as_deref()), (Some((team.id.as_str(), TeamRole::Admin)), Some("Ann")));
    assert_eq!(of("bob").await.unwrap().membership(), Some((team.id.as_str(), TeamRole::Member)));

    // Left out: kept. `null`: removed.
    service.decide("c", &claims(json!({"sub": "ann", "groups": ["staff"]}))).await.unwrap();
    assert!(of("ann").await.unwrap().membership().is_some());
    service.decide("d", &claims(json!({"sub": "ann", "groups": ["staff"], "department": ""}))).await.unwrap();
    assert!(of("ann").await.unwrap().membership().is_none());

    // Who is refused leaves nothing behind.
    for (token, extra) in [
        ("e", json!({"sub": "eve", "groups": ["visitor"], "department": "Sales"})),
        ("f", json!({"sub": "eve", "groups": ["staff"], "roles": ["customer"], "department": "Sales"})),
    ] {
        service.decide(token, &claims(extra)).await.unwrap();
    }
    assert_eq!(of("eve").await, None);
    assert_eq!(setup.directory.teams().await.unwrap().len(), 1);
}

#[tokio::test]
async fn an_unknown_team_id_changes_nothing() {
    let setup = Setup::new();
    let red = setup.directory.create_team("Red").await.unwrap();
    setup.directory.set_membership("u1", Some((&red.id, TeamRole::Member))).await.unwrap();
    let script = "function onLogin(ctx) { const t = ctx.user.team;
        return { roles: ['staff'], team: { id: 'missing' }, name: [t.name, t.role, ctx.teams.length].join('/') }; }";
    let service = setup.service(Some(script)).await;
    assert_eq!(name(&service, "t", &claims(json!({}))).await, "Red/member/1", "what the script is told");
    assert_eq!(setup.directory.team_of("u1").await.unwrap(), Some(red.id));
}

#[tokio::test]
async fn a_failed_run_decides_nothing_and_is_tried_again_soon() {
    let setup = Setup::new();
    let service = setup.service(Some(SCRIPT)).await;
    let broken = claims(json!({"mode": "throw", "groups": ["platform"]}));
    assert_eq!(service.decide("t", &broken).await, None);
    assert_eq!(service.decide("x", &claims(json!({"mode": "invalid"}))).await, None);
    assert_eq!(setup.directory.user("u1").await.unwrap(), None);
    // The outcome is kept for a moment: the same token does not run it again.
    let healed = claims(json!({"groups": ["staff"]}));
    assert_eq!(service.decide("t", &healed).await, None);
    skip(Duration::from_secs(31)).await;
    assert!(service.decide("t", &healed).await.is_some());
}

#[tokio::test]
async fn a_denied_role_of_the_token_cannot_be_laundered() {
    let policy = AuthorizationPolicy::new(&PolicyConfig { deny: vec!["customer".into()], ..Default::default() });
    let decision = LoginDecision { roles: set(&["staff"]), ..LoginDecision::default() };
    let own = claims(json!({"roles": ["customer", "other"]}));
    assert_eq!(Some(effective_roles(&policy, &own, Some(&decision))), set(&["customer", "staff"]));
    assert_eq!(Some(effective_roles(&policy, &own, None)), set(&["customer", "other"]));
}

const NAMED: &str = "function onLogin() { return { name: 'NAME' }; }";

fn named(name: &str) -> Option<String> {
    Some(NAMED.replace("NAME", name))
}

#[tokio::test]
async fn super_admins_store_and_disable_the_script() {
    let setup = Setup::new();
    let service = setup.service(None).await;
    let sue = super_admin("sue");
    let info = service.describe(&sue, true).await.unwrap();
    let expected = json!({
        "source": "none", "editable": true, "script": null, "timeout_ms": 5000, "updated_at": null,
        "updated_by": null, "active": true, "version": null,
    });
    assert_eq!(serde_json::to_value(&info).unwrap(), expected);
    assert_eq!(service.decide("t", &claims(json!({}))).await, None);

    let info = service.save(&sue, named("one"), true).await.unwrap();
    assert_eq!(
        (info.source, info.version, info.updated_by.as_deref()),
        (ScriptSource::Db, Some(1), Some("sue@example.com"))
    );
    assert_eq!(name(&service, "t", &claims(json!({}))).await, "one", "in force at once here");
    for (blank, version) in [(None, 2), (Some("  ".to_owned()), 3)] {
        let info = service.save(&sue, blank, true).await.unwrap();
        assert_eq!((info.source, info.script, info.version), (ScriptSource::None, None, Some(version)));
    }
    assert_eq!(service.decide("t", &claims(json!({}))).await, None);

    for (script, expected) in [("nonsense(", "failed to load"), (&"x".repeat(256 * 1024 + 1), "larger than 256 KiB")] {
        let error = service.save(&sue, Some(script.into()), true).await.unwrap_err();
        assert!(matches!(&error, Error::BadRequest(why) if why.contains(expected)), "{error}");
    }
    for caller in [user("ann"), api_key()] {
        assert!(matches!(service.describe(&caller, true).await, Err(Error::Forbidden(_))));
        assert!(matches!(service.save(&caller, None, true).await, Err(Error::Forbidden(_))));
        assert!(matches!(service.dry_run(&caller, None, &Object::new(), None).await, Err(Error::Forbidden(_))));
    }
}

#[tokio::test]
async fn other_replicas_follow_a_change_within_seconds() {
    let setup = Setup::new();
    let (here, there) = (setup.service(None).await, setup.service(None).await);
    here.save(&Caller::System, named("one"), true).await.unwrap();
    assert_eq!(name(&there, "t", &claims(json!({}))).await, "one");
    here.save(&Caller::System, named("two"), true).await.unwrap();
    assert_eq!(name(&there, "t", &claims(json!({}))).await, "one");
    skip(Duration::from_secs(4)).await;
    assert_eq!(name(&there, "t", &claims(json!({}))).await, "two");
}

#[tokio::test]
async fn a_configured_script_wins_and_is_read_only() {
    let setup = Setup::new();
    setup.service(None).await.save(&Caller::System, named("stored"), true).await.unwrap();
    let service = setup.service(named("configured").as_deref()).await;
    assert_eq!(name(&service, "t", &claims(json!({}))).await, "configured");
    let info = service.describe(&Caller::System, false).await.unwrap();
    assert_eq!((info.source, info.editable, info.active), (ScriptSource::Config, false, false));
    assert!(matches!(service.save(&Caller::System, None, true).await, Err(Error::Conflict(_))));

    let config = LoginConfig { script: None, timeout: TIMEOUT, worker: None };
    let bare = LoginService::new(config, None, None, Arc::default()).await.unwrap();
    assert!(!bare.describe(&Caller::System, true).await.unwrap().editable);
    assert!(matches!(bare.save(&Caller::System, None, true).await, Err(Error::Unavailable(_))));
    let config = LoginConfig { script: Some("nonsense(".into()), timeout: TIMEOUT, worker: None };
    assert!(LoginService::new(config, None, None, Arc::default()).await.is_err());
}

#[tokio::test]
async fn a_dry_run_shows_the_consequences_and_changes_nothing() {
    let setup = Setup::new();
    let red = setup.directory.create_team("Red").await.unwrap();
    setup.directory.set_membership("ann", Some((&red.id, TeamRole::Member))).await.unwrap();
    let service = setup.service(None).await;
    let run = |script: &str, claims: Value, sub: Option<&'static str>| {
        let (service, script) = (&service, Some(script.to_owned()));
        async move {
            let run = service.dry_run(&Caller::System, script, claims.as_object().unwrap(), sub).await.unwrap();
            serde_json::to_value(run).unwrap()
        }
    };
    let result =
        run(SCRIPT, json!({"groups": ["staff", "platform"], "display": "Ann", "department": "Blue"}), None).await;
    let expected = json!({
        "roles": ["platform", "staff"], "name": "Ann", "email": null,
        "team": {"id": null, "name": "Blue", "role": "member"}, "team_action": "create",
        "effective_roles": ["platform", "staff"], "permissions": ["access", "read", "super_admin"],
        "is_super_admin": true, "admitted": true,
    });
    assert_eq!((&result["ok"], &result["result"]), (&json!(true), &expected));

    let team = |team: &str| format!("function onLogin(ctx) {{ return {{ team: {team} }}; }}");
    for (script, action) in [
        (team("{ name: 'Red' }"), "assign"),
        (team("{ id: 'missing' }"), "unknown_team"),
        (team("null"), "clear"),
        (named("x").unwrap(), "keep"),
    ] {
        let result = run(&script, json!({}), None).await;
        assert_eq!((&result["result"]["team_action"], &result["result"]["admitted"]), (&json!(action), &json!(false)));
    }
    let who = "function onLogin(ctx) { return { name: ctx.user ? ctx.user.team.name : 'nobody' }; }";
    assert_eq!(run(who, json!({}), Some("ann")).await["result"]["name"], "Red");
    assert_eq!(run(who, json!({}), None).await["result"]["name"], "nobody");

    for (script, expected) in
        [("nonsense(", "failed to load"), (&team("5"), "object or null"), ("", "No login script is active")]
    {
        let result = run(script, json!({}), None).await;
        assert_eq!((&result["ok"], &result["result"]), (&json!(false), &json!(null)));
        assert!(result["error"].as_str().unwrap().contains(expected), "{result}");
    }
    assert_eq!(setup.directory.teams().await.unwrap().len(), 1);
    service.save(&Caller::System, named("active"), true).await.unwrap();
    assert_eq!(run("", json!({}), None).await["result"]["name"], "active");
}
