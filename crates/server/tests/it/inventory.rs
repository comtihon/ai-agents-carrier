//! The routes against those of the Python app, `fixtures/routes.json`.

use std::collections::{BTreeMap, BTreeSet};

use carrier_core::model::Permission;
use carrier_core::{json, Value};
use carrier_server::app::Foundation;
use carrier_server::http::{shape, RouteAuth};

use crate::support::Api;

/// Not served yet, by who brings them. Empty in the end; the test fails when
/// one of these is served, and when anything else is not.
const MISSING: &[&str] = &[];

/// Not served on purpose, with the reason; `docs/api.md` says so as well.
const DROPPED: &[(&str, &str)] = &[
    ("GET /docs", GENERATED),
    ("GET /docs/oauth2-redirect", GENERATED),
    ("GET /openapi.json", GENERATED),
    ("GET /redoc", GENERATED),
];
const GENERATED: &str = "a generated description of the API that no client reads; docs/api.md describes it";

/// What the Python app never had.
const NEW: &[(&str, Permission)] = &[
    ("GET /api/v1/integrations/github/app-names", Permission::Read),
    ("GET /api/v1/integrations/github/apps", Permission::Read),
    ("PUT /api/v1/integrations/github/apps/{}", Permission::Write),
    ("DELETE /api/v1/integrations/github/apps/{}", Permission::Delete),
    ("PUT /api/v1/integrations/github/apps/{}/limits", Permission::Write),
    ("POST /api/v1/integrations/github/apps/{}/manifest", Permission::Write),
    ("POST /api/v1/integrations/github/apps/{}/test", Permission::Write),
    ("GET /api/v1/integrations/gbrain/server-jobs", Permission::Read),
    ("PUT /api/v1/integrations/gbrain/server-jobs/{}", Permission::Write),
    ("GET /api/v1/integrations/{}/setups", Permission::Read),
    ("POST /api/v1/integrations/{}/setups", Permission::Write),
    ("POST /api/v1/integrations/{}/setups/check", Permission::Write),
    ("POST /api/v1/integrations/{}/setups/skip", Permission::Write),
    ("GET /api/v1/concurrency/limits", Permission::Read),
    ("POST /api/v1/concurrency/limits", Permission::Write),
    ("PUT /api/v1/concurrency/limits/{}", Permission::Write),
    ("DELETE /api/v1/concurrency/limits/{}", Permission::Write),
    ("PUT /api/v1/workflows/{}/star", Permission::Read),
    ("DELETE /api/v1/workflows/{}/star", Permission::Read),
    ("PUT /api/v1/users/{}/approvals", Permission::Write),
    ("GET /api/v1/agents/roles", Permission::Read),
    ("POST /api/v1/agents/builtin/open", Permission::Write),
    ("GET /api/v1/scripts/ai-search", Permission::Read),
    ("POST /api/v1/scripts/ai-search", Permission::Write),
    ("GET /api/v1/chat/threads", Permission::Read),
    ("POST /api/v1/chat/threads", Permission::Write),
    ("GET /api/v1/chat/threads/{}", Permission::Read),
    ("PUT /api/v1/chat/threads/{}", Permission::Write),
    ("DELETE /api/v1/chat/threads/{}", Permission::Write),
    ("GET /api/v1/chat/usage", Permission::Read),
    ("GET /api/v1/chat/usage/all", Permission::Read),
    ("GET /api/v1/chat/tools", Permission::Read),
    ("GET /api/v1/chat2/capabilities", Permission::ChatSessions),
    ("GET /api/v1/chat2/agents", Permission::ChatSessions),
    ("GET /api/v1/chat2/sessions", Permission::ChatSessions),
    ("POST /api/v1/chat2/sessions", Permission::ChatSessions),
    ("GET /api/v1/chat2/sessions/{}", Permission::ChatSessions),
    ("PATCH /api/v1/chat2/sessions/{}", Permission::ChatSessions),
    ("DELETE /api/v1/chat2/sessions/{}", Permission::ChatSessions),
    ("GET /api/v1/chat2/sessions/{}/entries", Permission::ChatSessions),
    ("GET /api/v1/chat2/sessions/{}/entries/{}/output", Permission::ChatSessions),
    ("GET /api/v1/chat2/sessions/{}/events", Permission::ChatSessions),
    ("POST /api/v1/chat2/sessions/{}/messages", Permission::ChatSessions),
    ("POST /api/v1/chat2/sessions/{}/interrupt", Permission::ChatSessions),
    ("POST /api/v1/chat2/sessions/{}/answers", Permission::ChatSessions),
    ("POST /api/v1/chat2/sessions/{}/seen", Permission::ChatSessions),
    ("GET /api/v1/drafts/workflows", Permission::Read),
    ("GET /api/v1/drafts/workflows/{}", Permission::Read),
    ("PUT /api/v1/drafts/workflows/{}", Permission::Write),
    ("DELETE /api/v1/drafts/workflows/{}", Permission::Write),
    ("POST /api/v1/drafts/workflows/{}/publish", Permission::Write),
    ("GET /api/v1/settings", Permission::Read),
    ("GET /api/v1/settings/{}", Permission::Read),
    ("PUT /api/v1/settings/{}", Permission::Write),
    ("GET /api/v1/apps", Permission::Read),
    ("PATCH /api/v1/apps/{}", Permission::Write),
    ("DELETE /api/v1/apps/{}", Permission::Delete),
    ("POST /api/v1/apps/keys", Permission::Write),
    ("POST /api/v1/apps/connections/lookup", Permission::Write),
    ("POST /api/v1/apps/connections/{}/approve", Permission::Write),
    ("POST /api/v1/apps/connections/{}/deny", Permission::Write),
    ("POST /api/v1/definition-repos/{}/confirm-deletions", Permission::Write),
    ("GET /api/v1/definition-repos/{}/conflicts/{}/{}", Permission::Read),
    ("POST /api/v1/definition-repos/{}/conflicts/{}/{}", Permission::Write),
    ("GET /api/v1/definition-repos/{}/restore", Permission::Read),
    ("POST /api/v1/definition-repos/{}/restore", Permission::Write),
    ("GET /api/v1/backup-state", Permission::Read),
    ("GET /api/v1/integrations/{}/dependents", Permission::Read),
    ("GET /api/v1/autoclean", Permission::Read),
    ("POST /api/v1/autoclean/preview", Permission::Write),
    ("GET /api/v1/autoclean/log", Permission::Read),
    ("GET /api/v1/autoclean/trash", Permission::Read),
    ("POST /api/v1/autoclean/trash/{}/restore", Permission::Write),
    ("GET /api/v1/autoclean/pins", Permission::Read),
    ("PUT /api/v1/autoclean/pins/{}/{}", Permission::Write),
    ("DELETE /api/v1/autoclean/pins/{}/{}", Permission::Delete),
    ("PUT /api/v1/integrations/{}/enabled", Permission::Write),
    ("GET /api/v1/statistics/agents", Permission::Read),
    ("GET /api/v1/statistics/runs", Permission::Read),
    ("GET /api/v1/statistics/datasources", Permission::Read),
    ("GET /api/v1/statistics/events", Permission::Read),
    ("GET /api/v1/statistics/runtimes", Permission::Read),
    ("GET /api/v1/statistics/runtimes/{}/usage", Permission::Read),
    ("GET /api/v1/statistics/teams/{}", Permission::Read),
    ("GET /api/v1/statistics/scripts", Permission::Read),
    ("GET /api/v1/statistics/scripts/{}", Permission::Read),
];

/// The same, for routes that authenticate their requests themselves.
const NEW_OPEN: &[&str] = &[
    "POST /api/v1/apps/connections",
    "POST /api/v1/apps/connections/redeem",
    "GET /api/v1/apps/connections/{}/poll",
    "GET /api/v1/apps/self",
    "DELETE /api/v1/apps/self",
    "POST /api/v1/apps/self/rotate",
    "POST /api/v1/apps/self/runs",
    "GET /api/v1/apps/self/runs/{}",
    "DELETE /api/v1/apps/self/runs/{}",
];

/// The program with every plugin.
async fn whole() -> Api {
    Api::from(Foundation::memory(&[]).unwrap(), carrier_server::plugins::all()).await
}

/// A route as the fixture names it: a parameter for the rest of the path looks
/// like any other, and an endpoint of several MCP servers goes by its prefix.
fn named(method: &str, path: &str) -> String {
    let shape = shape(path).replace("{*}", "{}");
    let shape = if method == "MCP" { shape.trim_end_matches("/{}") } else { &shape };
    format!("{method} {shape}")
}

fn permission(auth: &str) -> RouteAuth {
    match auth {
        "read" => RouteAuth::User(Permission::Read),
        "write" => RouteAuth::User(Permission::Write),
        "delete" => RouteAuth::User(Permission::Delete),
        "self" => RouteAuth::Open,
        other => panic!("unknown auth class {other}"),
    }
}

fn python() -> BTreeMap<String, RouteAuth> {
    let listed: Vec<Value> = serde_json::from_str(include_str!("../fixtures/routes.json")).unwrap();
    let text = |route: &Value, field: &str| route[field].as_str().unwrap().to_owned();
    let key = |route: &Value| named(&text(route, "method"), &text(route, "path"));
    listed.iter().map(|route| (key(route), permission(&text(route, "auth")))).collect()
}

#[tokio::test]
async fn every_route_is_served_or_listed_as_missing() {
    let api = whole().await;
    let served = api.app.routes().iter().map(|route| (named(&route.method, &route.path), route.auth));
    let served: BTreeMap<String, RouteAuth> = served.collect();
    let mut python = python();
    for (route, permission) in NEW {
        assert!(python.insert((*route).to_owned(), RouteAuth::User(*permission)).is_none(), "{route} is not new");
    }

    for route in NEW_OPEN {
        assert!(python.insert((*route).to_owned(), RouteAuth::Open).is_none(), "{route} is not new");
    }

    let missing: BTreeSet<&str> =
        python.keys().filter(|route| !served.contains_key(*route)).map(String::as_str).collect();
    let listed: BTreeSet<&str> = MISSING.iter().copied().collect();
    assert_eq!(listed.len(), MISSING.len(), "a route is listed twice");
    let dropped: BTreeSet<&str> = DROPPED.iter().map(|(route, _)| *route).collect();
    assert!(DROPPED.iter().all(|(_, why)| !why.is_empty()) && listed.is_disjoint(&dropped));
    let listed: BTreeSet<&str> = listed.union(&dropped).copied().collect();
    assert_eq!(missing, listed, "left: not served, right: listed as missing or dropped");

    let new: Vec<_> = served.keys().filter(|route| !python.contains_key(*route)).collect();
    assert!(new.is_empty(), "served, but unknown to clients: {new:?}");
    for (route, auth) in &served {
        assert_eq!(Some(auth), python.get(route), "{route}");
    }
}

/// Who authenticates is said twice: at the route and in the list the
/// middleware goes by. A disagreement would open a route or lock it.
#[tokio::test]
async fn open_routes_are_the_public_paths() {
    let api = whole().await;
    for route in api.app.routes() {
        let path = shape(&route.path).replace("{}", "x").replace("{*}", "x");
        let method = match route.method.as_str() {
            "MCP" => "POST",
            "WEBSOCKET" => "GET",
            method => method,
        };
        assert_eq!(carrier_auth::public_paths::is_public(method, &path), route.auth == RouteAuth::Open, "{route:?}");
    }
}

/// Carrier starts its housekeeping by workflows only: a job without one never
/// runs, and a workflow without its job does nothing.
#[tokio::test]
async fn every_maintenance_job_has_a_shipped_workflow_and_every_workflow_its_job() {
    let jobs = whole().await.app.services.maintenance_jobs.clone();
    assert_eq!(jobs, carrier_workflow::packs::system_jobs().unwrap());
    assert_eq!(jobs.len(), 16);
}

/// The compiler's tests use stand-ins for the types of other crates; these
/// are the real ones.
#[tokio::test]
async fn the_types_that_choose_a_way_may_have_several_routes() {
    let services = whole().await.app.services.clone();
    for kind in ["switch", "langgraph-agent", "claude-agent", "human_approval", "dynamic"] {
        let workflow = json!({ "id": kind, "name": kind, "steps": [
            { "id": "start", "type": "http", "next": "choose" },
            { "id": "choose", "type": kind, "agent_id": "a", "user_template": "x", "agents": ["a"], "goal": "x",
              "routes": [
                { "when": "str(verdict).strip().upper().startswith('PASS')", "next": "good" },
                { "when": "pr_url", "next": "good" },
                { "next": "bad" },
            ] },
            { "id": "good", "type": "python", "code": "pass" },
            { "id": "bad", "type": "python", "code": "pass" },
        ] });
        services.stored_workflows.put(&serde_json::from_value(workflow).unwrap()).await.unwrap();
    }
    let problems = services.definitions.check_stored(&*services.stored_workflows).await.unwrap();
    let ours: Vec<_> = problems.iter().map(|p| (&p.workflow_id, &p.message)).collect();
    assert!(ours.iter().all(|(_, message)| !message.contains("more than 1 route")), "{ours:?}");
    assert!(!ours.iter().any(|(id, _)| id.ends_with("-agent")), "{ours:?}");
}
