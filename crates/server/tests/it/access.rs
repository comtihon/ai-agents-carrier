//! Who gets in, and what a refusal looks like.

use axum::body::Body;
use axum::http::Request;
use carrier_auth::oidc::{OidcConfig, TokenValidator};
use carrier_core::{json, Value};
use carrier_net::jws::RsaSigner;
use carrier_net::test_keys::rsa;
use carrier_net::test_server::TestServer;
use carrier_server::app::{Foundation, Plugin};
use carrier_server::http::RouteAuth;
use carrier_steps::approvals::{ApprovalCase, CaseStatus, DecisionSource, NewCase};

use crate::support::{Api, Reply};

const ENFORCED: [(&str, &str); 8] = [
    ("AUTH_ACCESS_ROLES", "[\"READER\", \"WRITER\"]"),
    ("OAUTH_ENABLED", "true"),
    ("OAUTH_ISSUER", "https://id.example.com"),
    ("AUTH_ENFORCE_PERMISSIONS", "true"),
    ("AUTH_READ_ROLES", "[\"READER\", \"WRITER\"]"),
    ("AUTH_WRITE_ROLES", "[\"WRITER\"]"),
    ("AUTH_DELETE_ROLES", "[\"WRITER\"]"),
    ("AUTH_ADMIN_ROLES", "[\"ADMIN\"]"),
];

/// For [`Guarded`]: lets admins do what writers may, too.
pub const ADMINS_WRITE: [(&str, &str); 4] = [
    ("AUTH_ACCESS_ROLES", "[\"WRITER\", \"ADMIN\"]"),
    ("AUTH_READ_ROLES", "[\"WRITER\", \"ADMIN\"]"),
    ("AUTH_WRITE_ROLES", "[\"WRITER\", \"ADMIN\"]"),
    ("AUTH_DELETE_ROLES", "[\"WRITER\", \"ADMIN\"]"),
];

/// An API with users, whose tokens [`token`] signs.
pub struct Guarded {
    pub api: Api,
    provider: TestServer,
}

impl Guarded {
    async fn new() -> Self {
        Self::with(&[], Vec::new()).await
    }

    pub async fn with(vars: &[(&str, &str)], plugins: Vec<Box<dyn Plugin>>) -> Self {
        Self::on(Self::foundation(vars), plugins).await
    }

    /// Enforces permissions; for tests that store something first.
    pub fn foundation(vars: &[(&str, &str)]) -> Foundation {
        Foundation::memory(&[&ENFORCED[..], vars].concat()).unwrap()
    }

    pub async fn on(mut foundation: Foundation, plugins: Vec<Box<dyn Plugin>>) -> Self {
        let provider = TestServer::with(|_| (200, json!({ "keys": [rsa().jwk("k1")] }))).await;
        let config = OidcConfig {
            issuer: Some(provider.url()),
            jwks_url: Some(format!("{}/keys", provider.url())),
            ..OidcConfig::default()
        };
        foundation.tokens = Some(TokenValidator::new(foundation.trusted.clone(), config).unwrap());
        Self { api: Api::from(foundation, plugins).await, provider }
    }

    pub fn token(&self, user: &str, role: &str) -> String {
        self.token_of(user, role, None)
    }

    /// With the name the person has at the provider.
    pub fn token_of(&self, user: &str, role: &str, name: Option<&str>) -> String {
        let mut claims = json!({
            "sub": user, "iss": self.provider.url(), "exp": chrono::Utc::now().timestamp() + 300,
            "urn:zitadel:iam:org:project:roles": { role: { "1": "example.com" } },
        });
        if let Some(name) = name {
            claims["name"] = name.into();
        }
        let header = json!({ "kid": "k1" }).as_object().unwrap().clone();
        RsaSigner::from_pem(&rsa().pem).unwrap().sign(header, &claims).unwrap()
    }

    pub async fn call(&self, token: Option<&str>, method: &str, path: &str, body: Value) -> Reply {
        let mut request = Request::builder().method(method).uri(path).header("content-type", "application/json");
        if let Some(token) = token {
            request = request.header("authorization", format!("Bearer {token}"));
        }
        self.api.send(request.body(Body::from(body.to_string())).unwrap()).await
    }
}

#[tokio::test]
async fn nothing_but_the_open_routes_answers_without_a_token() {
    let guarded = Guarded::new().await;
    for route in guarded.api.app.routes().iter().filter(|route| route.auth != RouteAuth::Open) {
        let path = route.path.replace(['{', '}'], "");
        let reply = guarded.call(None, &route.method, &path, json!({})).await;
        assert_eq!(reply.status.as_u16(), 401, "{} {path}", route.method);
        assert_eq!(reply.json(), json!({ "detail": "Missing or malformed Authorization header" }));
    }
    assert_eq!(guarded.call(None, "GET", "/api/v1/no-such-path", json!({})).await.status.as_u16(), 401);
    guarded.call(None, "GET", "/health", json!({})).await.expect(200);
}

#[tokio::test]
async fn a_route_asks_for_its_permission() {
    let guarded = Guarded::new().await;
    let (reader, writer) = (guarded.token("rea", "READER"), guarded.token("wri", "WRITER"));
    let team = json!({ "name": "Blue", "steps": [], "id": "wf" });
    guarded.call(Some(&reader), "GET", "/api/v1/workflows", json!({})).await.expect(200);
    guarded.call(Some(&reader), "POST", "/api/v1/workflows", team.clone()).await.expect(403);
    guarded.call(Some(&reader), "DELETE", "/api/v1/workflows/wf", json!({})).await.expect(403);
    guarded.call(Some(&writer), "POST", "/api/v1/workflows", team).await.expect(201);
    guarded.call(Some("nonsense"), "GET", "/api/v1/workflows", json!({})).await.expect(401);
}

/// What is private is not there for anybody else: neither the workflow, nor
/// its runs, nor what they produced.
#[tokio::test]
async fn a_private_workflow_hides_its_runs() {
    let guarded = Guarded::new().await;
    let (owner, other) = (guarded.token("ann", "WRITER"), guarded.token("bob", "WRITER"));
    let gate = json!({
        "id": "secret", "name": "Secret", "visibility": "private",
        "steps": [{ "id": "ask", "type": "human_approval", "message": "Go?" }],
    });
    guarded.call(Some(&owner), "POST", "/api/v1/workflows", gate).await.expect(201);
    let start = json!({ "workflow_id": "secret", "user_request": "go" });
    let run = guarded.call(Some(&owner), "POST", "/api/v1/workflows/runs", start.clone()).await.expect(200);
    let run = run["id"].as_str().unwrap().to_owned();

    let base = format!("/api/v1/workflows/runs/{run}");
    let hidden = [
        ("GET", "/api/v1/workflows/secret".to_owned(), json!({})),
        ("GET", "/api/v1/workflows/secret/graph".to_owned(), json!({})),
        ("POST", "/api/v1/workflows/runs".to_owned(), start),
        ("GET", base.clone(), json!({})),
        ("GET", format!("{base}/trace"), json!({})),
        ("POST", format!("{base}/approve"), json!({})),
        ("POST", format!("{base}/reject"), json!({})),
        ("POST", format!("{base}/terminate"), json!({})),
        ("POST", format!("{base}/retry"), json!({})),
        ("POST", format!("{base}/restart-from-step"), json!({ "step_id": "ask" })),
        ("DELETE", base.clone(), json!({})),
        ("GET", format!("/api/v1/runs/{run}/data"), json!({})),
        ("GET", format!("/api/v1/runs/{run}/data/x"), json!({})),
        ("GET", format!("/api/v1/runs/{run}/outputs"), json!({})),
        ("GET", format!("/api/v1/runs/{run}/outputs/ask.md"), json!({})),
    ];
    for (method, path, body) in hidden {
        guarded.call(Some(&other), method, &path, body).await.expect(404);
    }
    for path in ["/api/v1/workflows/runs", "/api/v1/workflows/runs?workflow_id=secret", "/api/v1/workflows/runs/groups"]
    {
        assert_eq!(guarded.call(Some(&other), "GET", path, json!({})).await.expect(200)["total"], 0, "{path}");
        assert_eq!(guarded.call(Some(&owner), "GET", path, json!({})).await.expect(200)["total"], 1, "{path}");
    }
    guarded.call(Some(&owner), "GET", &base, json!({})).await.expect(200);
}

/// A decision is recorded for the person the token names.
#[tokio::test]
async fn an_approval_names_who_gave_it() {
    let guarded = Guarded::new().await;
    let ann = guarded.token("ann", "WRITER");
    let gate =
        json!({ "id": "gate", "name": "Gate", "steps": [{ "id": "ask", "type": "human_approval", "message": "Go?" }] });
    guarded.call(Some(&ann), "POST", "/api/v1/workflows", gate).await.expect(201);
    let start = json!({ "workflow_id": "gate", "user_request": "go" });
    let run = guarded.call(Some(&ann), "POST", "/api/v1/workflows/runs", start).await.expect(200);
    let path = format!("/api/v1/workflows/runs/{}", run["id"].as_str().unwrap());
    let mut shown = Value::Null;
    for wanted in ["waiting_approval", "completed"] {
        for _ in 0..500 {
            shown = guarded.call(Some(&ann), "GET", &path, json!({})).await.expect(200);
            if shown["status"] == wanted {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert_eq!(shown["status"], wanted);
        if wanted == "waiting_approval" {
            guarded.call(Some(&ann), "POST", &format!("{path}/approve"), json!({})).await.expect(200);
        }
    }
    let given = &shown["intermediate_outputs"]["approval_history"][0];
    assert_eq!((&given["approver_id"], &given["approver_source"]), (&json!("ann"), &json!("ui")));
}

/// Opens a case, and answers it with `body` as `token`.
async fn decided(api: &Api, answer: impl AsyncFn(String) -> Reply) -> Value {
    let case =
        NewCase { workflow_id: "wf".into(), source: "shop".into(), operation: "wipe".into(), ..NewCase::default() };
    let case = api.app.services.approvals.open(case).await.unwrap();
    answer(format!("/api/v1/approvals/{}", case.id)).await.expect(200)
}

/// A name in the body cannot put a decision on somebody else.
#[tokio::test]
async fn a_signed_in_user_decides_in_their_own_name() {
    let forged = json!({ "approved": true, "decided_by_name": "Mallory", "decided_by_id": "mallory" });
    let guarded = Guarded::new().await;
    let ann = guarded.token("ann", "WRITER");
    let shown = decided(&guarded.api, async |path| {
        guarded.call(Some(&ann), "POST", &format!("{path}/decide"), forged.clone()).await
    });
    let shown = shown.await;
    assert_eq!((&shown["decided_by_id"], &shown["decided_by_name"]), (&json!("ann"), &json!("ann")));

    // A service speaks for the people it asked.
    let open = Api::new(&[]).await;
    let shown = decided(&open, async |path| open.post(&format!("{path}/decide"), forged.clone()).await).await;
    assert_eq!((&shown["decided_by_id"], &shown["decided_by_name"]), (&json!("mallory"), &json!("Mallory")));
}

#[tokio::test]
async fn a_signed_in_user_vetoes_in_their_own_name() {
    let vetoable = async |api: &Api| {
        let deadline = chrono::Utc::now() + chrono::Duration::minutes(5);
        let case = ApprovalCase {
            id: "apr_veto".into(),
            status: CaseStatus::Approved,
            decision_source: Some(DecisionSource::MetaLlm),
            veto_deadline: Some(deadline),
            ..ApprovalCase::default()
        };
        api.app.services.store.repository::<ApprovalCase>().insert(&case).await.unwrap();
    };
    let (path, forged) = ("/api/v1/approvals/apr_veto/veto", json!({ "by": "Mallory" }));
    let guarded = Guarded::new().await;
    vetoable(&guarded.api).await;
    let ann = guarded.token("ann", "WRITER");
    assert_eq!(guarded.call(Some(&ann), "POST", path, forged.clone()).await.expect(200)["vetoed_by"], "ann");

    let open = Api::new(&[]).await;
    vetoable(&open).await;
    assert_eq!(open.post(path, forged).await.expect(200)["vetoed_by"], "Mallory");
}
