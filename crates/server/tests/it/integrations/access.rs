//! Settings of the organisation are for super admins, and what is not
//! configured says so.

use axum::body::Body;
use axum::http::Request;
use carrier_auth::oidc::{OidcConfig, TokenValidator};
use carrier_core::model::{AgentDefinition, Visibility, WorkflowDefinition};
use carrier_core::ports::Repository;
use carrier_core::{json, Value};
use carrier_net::jws::RsaSigner;
use carrier_net::test_keys::rsa;
use carrier_net::test_server::TestServer;
use carrier_server::app::Foundation;
use carrier_server::plugins::integrations::Endpoints;

use super::{api, plugins};
use crate::support::{Api, Reply};

const USERS: [(&str, &str); 8] = [
    ("AUTH_ENFORCE_PERMISSIONS", "true"),
    ("OAUTH_ENABLED", "true"),
    ("OAUTH_ISSUER", "https://id.example.com"),
    ("AUTH_ACCESS_ROLES", "[\"READER\", \"WRITER\", \"ROOT\"]"),
    ("AUTH_READ_ROLES", "[\"READER\", \"WRITER\", \"ROOT\"]"),
    ("AUTH_WRITE_ROLES", "[\"WRITER\", \"ROOT\"]"),
    ("AUTH_DELETE_ROLES", "[\"WRITER\", \"ROOT\"]"),
    ("AUTH_SUPER_ADMIN_ROLES", "[\"ROOT\"]"),
];

/// People signed in with one of the roles.
struct Login(TestServer);

impl Login {
    async fn new() -> Self {
        Self(TestServer::with(|_| (200, json!({ "keys": [rsa().jwk("k1")] }))).await)
    }

    fn guard(&self, foundation: &mut Foundation) {
        let config = OidcConfig {
            issuer: Some(self.0.url()),
            jwks_url: Some(format!("{}/keys", self.0.url())),
            ..OidcConfig::default()
        };
        foundation.tokens = Some(TokenValidator::new(foundation.trusted.clone(), config).unwrap());
    }

    fn token(&self, role: &str) -> String {
        let claims = json!({
            "sub": role, "iss": self.0.url(), "exp": chrono::Utc::now().timestamp() + 300,
            "urn:zitadel:iam:org:project:roles": { role: { "1": "example.com" } },
        });
        let header = json!({ "kid": "k1" }).as_object().unwrap().clone();
        RsaSigner::from_pem(&rsa().pem).unwrap().sign(header, &claims).unwrap()
    }
}

async fn ask(api: &Api, token: &str, method: &str, path: &str, body: &Value) -> Reply {
    let request = Request::builder().method(method).uri(format!("/api/v1/{path}"));
    let request = request.header("authorization", format!("Bearer {token}"));
    let request = request.header("content-type", "application/json").body(Body::from(body.to_string())).unwrap();
    api.send(request).await
}

#[tokio::test]
async fn only_super_admins_see_or_change_settings_of_the_organisation() {
    let login = Login::new().await;
    let mut foundation = Foundation::memory(&USERS).unwrap();
    // As carrier creates those of an integration when nobody asked for them.
    let waiting = json!({ "id": "waiting", "integration": "github", "awaits_setup": true, "enabled": false });
    let workflows: std::sync::Arc<dyn Repository<WorkflowDefinition>> = foundation.store.repository();
    workflows.insert(&serde_json::from_value(waiting).unwrap()).await.unwrap();
    login.guard(&mut foundation);
    let api = Api::from(foundation, plugins(Endpoints::default())).await;
    let (writer, root) = (login.token("WRITER"), login.token("ROOT"));
    let nothing = json!({});
    let ask = |token: &str, method: &str, path: &str| {
        let (token, method, path) = (token.to_owned(), method.to_owned(), path.to_owned());
        let (api, nothing) = (&api, &nothing);
        async move { ask(api, &token, &method, &path, nothing).await }
    };
    let call = |token: &str, method: &str, path: &str| ask(token, method, &format!("integrations/{path}"));
    for (method, path) in [
        ("GET", "github"),
        ("PUT", "github"),
        ("DELETE", "github"),
        ("POST", "github/test"),
        ("GET", "github/install-url"),
        ("POST", "github/manifest"),
        ("GET", "github/installations"),
        ("POST", "github/installations/1/refresh"),
        ("DELETE", "github/installations/1"),
        ("GET", "github/apps"),
        ("PUT", "github/apps/workflows"),
        ("DELETE", "github/apps/workflows"),
        ("POST", "github/apps/workflows/test"),
        ("POST", "github/apps/workflows/manifest"),
        ("GET", "github/policy"),
        ("PUT", "github/policy"),
        ("GET", "sentry"),
        ("PUT", "sentry"),
        ("DELETE", "sentry"),
        ("GET", "gbrain"),
        ("PUT", "gbrain"),
        ("DELETE", "gbrain"),
        ("GET", "gbrain/teams/t"),
        ("PUT", "gbrain/teams/t"),
        ("DELETE", "gbrain/teams/t"),
        ("GET", "gbrain/server-jobs"),
    ] {
        let refused = call(&writer, method, path).await.expect(403);
        assert_eq!(refused, json!({ "detail": "Integration settings need super admin" }), "{method} {path}");
    }
    let lifted = json!({ "allow": [], "deny": [] });
    let limits = "integrations/github/apps/workflows/limits";
    let refused = self::ask(&api, &writer, "PUT", limits, &lifted).await.expect(403);
    assert_eq!(refused, json!({ "detail": "Integration settings need super admin" }));
    for (method, path) in [("GET", ""), ("POST", ""), ("POST", "/check"), ("POST", "/skip")] {
        call(&writer, method, &format!("github/setups{path}")).await.expect(403);
    }
    // The built-in agents are for the same people as what an integration ships.
    ask(&writer, "POST", "agents/builtin/open").await.expect(403);
    ask(&writer, "GET", "agents/carrier-coder").await.expect(404);
    let opened = ask(&root, "POST", "agents/builtin/open").await.expect(200);
    assert_eq!(opened["agents"][0], json!({ "id": "carrier-coder", "outcome": "created" }));
    for method in ["GET", "PUT", "DELETE"] {
        ask(&writer, method, "agents/carrier-coder").await.expect(404);
    }
    assert!(!ask(&writer, "GET", "agents").await.expect(200).to_string().contains("carrier-coder"));
    ask(&root, "GET", "agents/carrier-coder").await.expect(200);
    // It has no owner, and still not everybody may see or change it.
    for method in ["GET", "PUT", "DELETE"] {
        ask(&writer, method, "workflows/waiting").await.expect(404);
    }
    ask(&root, "GET", "workflows/waiting").await.expect(200);
    for path in ["github", "github/apps", "github/policy", "github/setups", "sentry", "gbrain"] {
        call(&root, "GET", path).await.expect(200);
    }
    assert_eq!(call(&writer, "GET", "gbrain/brains").await.expect(200)["can_configure"], false);
    assert_eq!(call(&root, "GET", "gbrain/brains").await.expect(200)["can_configure"], true);
    call(&writer, "GET", "mcp/access-presets").await.expect(200);
    // Whoever edits workflows chooses among the names.
    assert_eq!(call(&writer, "GET", "github/app-names").await.expect(200), json!({ "names": [] }));
    call(&login.token("READER"), "GET", "github/app-names").await.expect(403);
}

const MAINTAINER: &str = "gbrain-maintainer";
const DREAMS: [&str; 4] =
    ["gbrain-dream-drift", "gbrain-dream-enrich-thin", "gbrain-dream-patterns", "gbrain-dream-synthesize"];

/// A carrier that is connected to a brain and has its default workflows.
fn with_brain() -> Foundation {
    let packs = concat!(env!("CARGO_MANIFEST_DIR"), "/../../graphs/integrations");
    let vars = [("GBRAIN_URL", "http://127.0.0.1:9/mcp"), ("GBRAIN_API_KEY", "k"), ("INTEGRATION_PACKS_PATH", packs)];
    Foundation::memory(&[&USERS[..], &vars[..]].concat()).unwrap()
}

/// What an earlier version installed as public goes on working when the start
/// with this one makes it private, whoever owns which part of it.
#[tokio::test]
async fn the_workflows_of_a_pack_keep_its_agent_when_it_becomes_private() {
    let before = with_brain();
    let store = before.store.clone();
    let seeded = Api::from(before, carrier_server::plugins::all()).await;
    assert_eq!(seeded.app.services.integrations.seed().await.iter().filter(|id| id.starts_with("gbrain-")).count(), 13);
    let (workflows, agents) = (store.repository::<WorkflowDefinition>(), store.repository::<AgentDefinition>());
    let installed: Vec<_> =
        workflows.list().await.unwrap().into_iter().filter(|w| w.id.starts_with("gbrain-")).collect();
    let maintainer = agents.get(MAINTAINER).await.unwrap().unwrap();

    let login = Login::new().await;
    let root = login.token("ROOT");
    let people = [None, Some("ROOT"), Some("SOMEBODY")];
    for (agents_owner, workflows_owner) in people.iter().flat_map(|a| people.iter().map(move |w| (*a, *w))) {
        // An agent with an owner came with a setup, which marks it.
        let mut agent = maintainer.clone();
        agent.ownership.visibility = Visibility::Public;
        agent.ownership.grants.clear();
        agent.ownership.owner_id = agents_owner.map(str::to_owned);
        agent.managed_by = agents_owner.map(|_| "integration:gbrain".to_owned());
        let mut placed = serde_json::to_value(&agent).unwrap();
        placed["default_runtime"] = "k8s".into();
        placed["helm_chart"] = "oci://registry.example.com/charts/agent".into();
        let agent: AgentDefinition = serde_json::from_value(placed).unwrap();

        let mut foundation = with_brain();
        login.guard(&mut foundation);
        let store = foundation.store.clone();
        let (workflows, agents) = (store.repository::<WorkflowDefinition>(), store.repository::<AgentDefinition>());
        agents.insert(&agent).await.unwrap();
        for workflow in &installed {
            let mut workflow = workflow.clone();
            workflow.ownership.visibility = Visibility::Public;
            workflow.ownership.owner_id = workflows_owner.map(str::to_owned);
            workflows.insert(&workflow).await.unwrap();
        }
        // Somebody's copy, made before.
        let mut copy = installed.iter().find(|w| w.id == DREAMS[0]).unwrap().clone();
        (copy.id, copy.managed_by, copy.default_key) = ("gbrain-copy".into(), None, None);
        copy.ownership.visibility = Visibility::Public;
        copy.ownership.owner_id = Some("SOMEBODY".into());
        workflows.insert(&copy).await.unwrap();

        let api = Api::from(foundation, carrier_server::plugins::all()).await;
        api.app.services.integrations.seed().await;

        let case = format!("agent of {agents_owner:?}, workflows of {workflows_owner:?}");
        let converted = agents.get(MAINTAINER).await.unwrap().unwrap();
        assert_eq!(converted.ownership.visibility, Visibility::Private, "{case}");
        let kept = |agent: &AgentDefinition| {
            let mut agent = serde_json::to_value(agent).unwrap();
            for changed in ["visibility", "grants", "managed_by"] {
                agent.as_object_mut().unwrap().remove(changed);
            }
            agent
        };
        assert_eq!(kept(&converted), kept(&agent), "{case}");
        for workflow in &installed {
            let now = workflows.get(&workflow.id).await.unwrap().unwrap();
            assert!(!now.enabled && now.ownership.visibility == Visibility::Private, "{case}: {}", now.id);
            assert_eq!(now.ownership.owner_id.as_deref(), workflows_owner, "{case}: {}", now.id);
        }
        // A save checks what the workflow uses.
        for id in DREAMS.into_iter().chain(["gbrain-copy"]) {
            let path = format!("workflows/{id}");
            let stored = ask(&api, &root, "GET", &path, &Value::Null).await.expect(200);
            assert!(stored["steps"].to_string().contains(MAINTAINER), "{id}");
            let saved = ask(&api, &root, "PUT", &path, &stored).await;
            assert_eq!(saved.status.as_u16(), 200, "{case}: {id}: {}", saved.json());
        }
        let path = format!("workflows/{}/duplicate", DREAMS[1]);
        let made = ask(&api, &root, "POST", &path, &json!({})).await;
        assert!(made.status.is_success(), "{case}: {}", made.json());
        let path = format!("workflows/{}", made.json()["id"].as_str().unwrap());
        let copy = ask(&api, &root, "GET", &path, &Value::Null).await.expect(200);
        let saved = ask(&api, &root, "PUT", &path, &copy).await;
        assert_eq!(saved.status.as_u16(), 200, "{case}: a new copy: {}", saved.json());
        ask(&api, &login.token("WRITER"), "GET", &format!("agents/{MAINTAINER}"), &Value::Null).await.expect(404);
    }
}

#[tokio::test]
async fn health_names_what_is_not_configured() {
    let api = api(&[]).await;
    for name in ["brain", "sentry"] {
        let health = api.get(&format!("/health/{name}")).await.expect(200);
        assert_eq!(health["status"], "not_configured", "{name}: {health}");
    }
}
