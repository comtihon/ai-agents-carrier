use std::time::Duration;

use carrier_core::json;
use carrier_core::model::TeamRole;
use carrier_net::test_server::TestServer;
use carrier_net::{HttpClient, HttpOptions};
use carrier_store::MemoryStore;

use super::*;
use crate::login::LoginConfig;
use crate::oidc::OidcConfig;
use crate::policy::PolicyConfig;
use crate::testing::directory;

const KEY: &str = "management-key";

struct Setup {
    _server: TestServer,
    directory: Arc<Directory>,
    auth: Authenticator,
}

/// Every token is an opaque one: `<sub>:<role>,<role>`.
async fn setup(enforce: bool, script: Option<&str>) -> Setup {
    let server = TestServer::with(|request| {
        let header =
            request.lines().find_map(|l| l.split_once(": ").filter(|(n, _)| n.eq_ignore_ascii_case("authorization")));
        let token = header.and_then(|(_, v)| v.strip_prefix("Bearer ")).unwrap_or_default();
        match token.split_once(':') {
            Some((sub, roles)) => {
                let roles: Vec<_> = roles.split(',').collect();
                (200, json!({"sub": sub, "roles": roles, "email": format!("{sub}@x")}))
            }
            None => (401, json!({})),
        }
    })
    .await;
    let names = |names: &[&str]| names.iter().map(|n| (*n).to_owned()).collect::<Vec<_>>();
    let policy = Arc::new(AuthorizationPolicy::new(&PolicyConfig {
        enforce,
        access: names(&["staff"]),
        read: names(&["staff"]),
        write: names(&["author"]),
        admin: names(&["ops"]),
        deny: names(&["customer"]),
        ..PolicyConfig::default()
    }));
    let config = OidcConfig { issuer: Some(server.url()), ..OidcConfig::default() };
    let tokens = TokenValidator::new(HttpClient::trusted(HttpOptions::default()).unwrap(), config).unwrap();
    let directory = directory(&MemoryStore::new());
    let login = LoginConfig { script: script.map(str::to_owned), timeout: Duration::from_secs(5), worker: None };
    let login = LoginService::new(login, None, Some(directory.clone()), policy.clone()).await.unwrap();
    let auth = Authenticator::new(Some(tokens), policy, Some(directory.clone()), Some(Arc::new(login)), Some(KEY));
    Setup { _server: server, directory, auth }
}

async fn request(setup: &Setup, method: &str, token: &str) -> Result<Option<Caller>> {
    setup.auth.request(method, "/api/v1/agents", Some(&format!("Bearer {token}"))).await
}

fn refusal<T: std::fmt::Debug>(result: Result<T>) -> (u16, String) {
    match result.unwrap_err() {
        Error::Unauthorized(why) => (401, why),
        Error::Forbidden(why) => (403, why),
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn a_request_needs_a_valid_token_and_the_permission_of_its_method() {
    let setup = setup(true, None).await;
    let caller = request(&setup, "GET", "ann:staff").await.unwrap().unwrap();
    let subject = caller.subject().unwrap();
    assert_eq!((subject.id.as_str(), subject.name.as_deref(), subject.is_super_admin), ("ann", Some("ann@x"), false));
    assert!(caller.has(Permission::Read) && !caller.has(Permission::Write));
    assert!(setup.directory.user("ann").await.unwrap().is_some());

    for (method, token, status, text) in [
        ("POST", "ann:staff", 403, "Missing 'write' permission"),
        ("DELETE", "ann:staff,author", 403, "Missing 'delete' permission"),
        ("GET", "eve:visitor", 403, "Not authorized to access this service"),
        ("GET", "eve:staff,customer", 403, "Not authorized to access this service"),
        ("GET", "junk", 401, "Token rejected by userinfo endpoint"),
        ("GET", ":staff", 401, "Invalid token: it names no subject"),
        // The management key opens only the management endpoint.
        ("GET", KEY, 401, "Token rejected by userinfo endpoint"),
    ] {
        assert_eq!(refusal(request(&setup, method, token).await), (status, text.into()), "{method} {token}");
    }
    for header in [None, Some(""), Some("Basic x"), Some("Bearer "), Some("bearer ann:staff")] {
        let refusal = refusal(setup.auth.request("GET", "/api/v1/agents", header).await);
        assert_eq!(refusal, (401, "Missing or malformed Authorization header".into()));
    }
    assert_eq!(setup.auth.request("GET", "/health", None).await.unwrap(), None);
    assert!(setup.directory.user("eve").await.unwrap().is_none(), "who is refused is not recorded");
}

#[tokio::test]
async fn shadow_mode_admits_everyone_but_makes_nobody_super_admin() {
    let setup = setup(false, None).await;
    let caller = request(&setup, "DELETE", "eve:visitor").await.unwrap().unwrap();
    assert!(caller.has(Permission::Admin));
    assert!(!caller.subject().unwrap().is_super_admin);
    let caller = request(&setup, "GET", "sue:staff,ops").await.unwrap().unwrap();
    assert!(caller.subject().unwrap().is_super_admin);
}

#[tokio::test]
async fn the_login_script_decides_roles_name_and_team() {
    let script = "function onLogin(ctx) { return ctx.claims.sub === 'eve' ? { roles: ['visitor'] }
        : { roles: ['staff', 'ops'], name: 'Script Name', team: { name: 'Data', role: 'admin' } }; }";
    let setup = setup(true, Some(script)).await;
    let caller = request(&setup, "GET", "ann:nothing").await.unwrap().unwrap();
    let team = setup.directory.teams().await.unwrap().remove(0);
    let subject = caller.subject().unwrap();
    assert_eq!((subject.name.as_deref(), subject.is_super_admin), (Some("Script Name"), true));
    assert_eq!(subject.team, Some((team.id, TeamRole::Admin)));
    assert_eq!(refusal(request(&setup, "GET", "eve:staff").await).0, 403);
}

#[tokio::test]
async fn the_management_endpoint_takes_its_key_or_a_user() {
    let setup = setup(true, None).await;
    let caller = setup.auth.management(Some(&format!("Bearer {KEY}"))).await.unwrap();
    assert!(matches!(caller, Caller::ApiKey { .. }));
    assert!(caller.has(Permission::Write) && !caller.has(Permission::Admin));
    let caller = setup.auth.management(Some("Bearer ann:staff")).await.unwrap();
    assert_eq!(caller.subject().unwrap().id, "ann");
    assert_eq!(refusal(setup.auth.management(Some("Bearer eve:visitor")).await).0, 403);
    for header in [None, Some("Bearer "), Some(KEY), Some("Bearer management-kez")] {
        assert_eq!(refusal(setup.auth.management(header).await).0, 401, "{header:?}");
    }
}

#[tokio::test]
async fn without_authentication_everyone_is_the_system_except_for_management() {
    for key in [None, Some(""), Some("  ")] {
        let auth = Authenticator::new(None, Arc::default(), None, None, key);
        assert_eq!(auth.request("DELETE", "/api/v1/agents/x", None).await.unwrap(), Some(Caller::System));
        assert!(!auth.enabled());
        for header in [None, Some("Bearer "), Some("Bearer   "), Some("Bearer x")] {
            assert_eq!(refusal(auth.management(header).await), (401, "Unauthorized".into()));
        }
    }
}

#[test]
fn secrets_match_only_when_equal_and_set() {
    assert!(secrets_match("a", "a"));
    for (presented, expected) in [("a", "b"), ("", ""), ("a", ""), ("", "a"), ("aa", "a")] {
        assert!(!secrets_match(presented, expected));
    }
}
