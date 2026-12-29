use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use carrier_auth::directory::Team;
use carrier_auth::grants::{BrainGrant, Envelope, GrantedBrain};
use carrier_core::model::WorkflowDefinition;
use carrier_core::ports::{KeyValueStore, MaintenanceJob, Repository};
use carrier_core::step::StepType;
use carrier_core::{json, Error, Object, Result, Value};
use carrier_graph::{NodeContext, NodeOutcome};
use carrier_net::EgressPolicy;
use carrier_store::memory::MemoryLeaseStore;
use chrono::Utc;
use futures::FutureExt;
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

use super::bridge::write_slug;
use super::*;
use crate::mcp::{respond, McpService};
use crate::shared::secrets::SecretInput;
use crate::shared::settings::IntegrationDoc;
use crate::shared::signature;
use crate::testing::{
    build, clients, context, done, fatal, object, run, vault, workflow, MemoryKv, MemoryRepo, Runs, Starter,
};

/// A gbrain that implements the executor contract, with its token endpoint.
pub(super) struct Fake {
    server: MockServer,
    pub(super) state: Arc<FakeState>,
}

#[derive(Default)]
pub(super) struct FakeState {
    /// Calls of tools with the authorization and run id they came with.
    pub(super) calls: Mutex<Vec<(String, Object, String, String)>>,
    pub(super) busy: Mutex<u32>,
    pub(super) events: Mutex<Vec<Value>>,
    pub(super) items: Mutex<Vec<Value>>,
    /// Bearers it accepts; empty = any.
    pub(super) accepts: Mutex<Vec<String>>,
    minted: Mutex<Vec<(String, String)>>,
}

#[async_trait]
impl McpService for FakeState {
    fn name(&self) -> &str {
        "gbrain"
    }
    async fn list_tools(&self) -> Result<Vec<Value>> {
        Ok(vec![json!({"name": "whoami", "inputSchema": {}})])
    }
    async fn call_tool(&self, name: &str, arguments: Object) -> Result<Value> {
        let argument = |name: &str| arguments.get(name).cloned().unwrap_or_default();
        let failed =
            |error: Value| Ok(json!({"isError": true, "content": [{"type": "text", "text": error.to_string()}]}));
        let answer = match name {
            "run_maintenance" => {
                let mut busy = self.busy.lock().unwrap();
                if *busy > 0 {
                    *busy -= 1;
                    return failed(json!({"error": {"code": "maintenance_busy", "retry_after_ms": 10}}));
                }
                let batch: u64 = argument("cursor").as_str().map_or(0, |c| c[1..].parse().unwrap()) + 1;
                let last = if argument("phase") == "sync" { 3 } else { 100 };
                let next = (batch < last).then(|| format!("b{batch}"));
                json!({"done": batch >= last, "next_cursor": next, "stats": {"processed": 10, "errors": 0},
                    "spent_usd": 0.4})
            }
            "list_events" => {
                let after = argument("after").as_str().unwrap_or_default().to_owned();
                let events = self.events.lock().unwrap();
                let new = |e: &&Value| e["cursor"].as_str().unwrap() > after.as_str();
                let page: Vec<_> = events.iter().filter(new).take(100).cloned().collect();
                let next = page.last().map(|e| e["cursor"].clone());
                json!({"events": page, "next_cursor": next})
            }
            "plan_maintenance" => json!({"items": *self.items.lock().unwrap()}),
            "get_brain_health" | "search" | "put_page" | "remember" | "submit_maintenance_result" => {
                json!({"ok": true})
            }
            _ => return failed(json!("no such tool")),
        };
        Ok(json!({"content": [{"type": "text", "text": answer.to_string()}]}))
    }
}

impl FakeState {
    fn answer(&self, request: &Request) -> ResponseTemplate {
        let header = |name: &str| request.headers.get(name).map(|v| v.to_str().unwrap().to_owned()).unwrap_or_default();
        let authorization = header("authorization");
        if request.url.path() == "/token" {
            let form = String::from_utf8(request.body.clone()).unwrap();
            let mut minted = self.minted.lock().unwrap();
            minted.push((authorization, form));
            let token = format!("oauth-{}", minted.len());
            return ResponseTemplate::new(200).set_body_json(json!({"access_token": token, "expires_in": 3600}));
        }
        let accepts = self.accepts.lock().unwrap();
        if !accepts.is_empty() && !accepts.iter().any(|token| authorization == format!("Bearer {token}")) {
            return ResponseTemplate::new(401);
        }
        let message: Value = serde_json::from_slice(&request.body).unwrap();
        if message["method"] == "tools/call" {
            let (name, arguments) = (&message["params"]["name"], &message["params"]["arguments"]);
            let name = name.as_str().unwrap().to_owned();
            self.calls.lock().unwrap().push((
                name,
                object(arguments.clone()),
                authorization,
                header("x-carrier-run-id"),
            ));
        }
        match respond(self, &message).now_or_never().unwrap() {
            Some(answer) => ResponseTemplate::new(200).set_body_json(answer),
            None => ResponseTemplate::new(202),
        }
    }
}

impl Fake {
    pub(super) async fn start() -> Self {
        let server = MockServer::start().await;
        let state = Arc::new(FakeState::default());
        let script = Arc::clone(&state);
        let respond = move |request: &Request| script.answer(request);
        Mock::given(wiremock::matchers::any()).respond_with(respond).mount(&server).await;
        Self { server, state }
    }

    fn url(&self) -> String {
        format!("{}/mcp", self.server.uri())
    }

    pub(super) fn deployment(&self, key: &str) -> BrainDeployment {
        BrainDeployment {
            url: self.url(),
            auth: BrainAuth::ApiKey(key.into()),
            tool_prefix: String::new(),
            write_namespace: String::new(),
            timeout: Duration::ZERO,
            wake_secret: "wake".into(),
        }
    }

    fn oauth(&self, method: TokenAuthMethod) -> BrainDeployment {
        let client = OAuthClient {
            token_url: format!("{}/token", self.server.uri()),
            client_id: "carrier".into(),
            client_secret: "s3cret".into(),
            scope: "read executor".into(),
            method,
        };
        BrainDeployment { auth: BrainAuth::ClientCredentials(client), ..self.deployment("") }
    }

    pub(super) fn calls(&self, tool: &str) -> Vec<Object> {
        let calls = self.state.calls.lock().unwrap();
        calls.iter().filter(|call| call.0 == tool).map(|call| call.1.clone()).collect()
    }

    pub(super) fn add_event(&self, kind: &str) {
        let mut events = self.state.events.lock().unwrap();
        let n = events.len() + 1;
        events.push(json!({"id": format!("ev-{n}"), "cursor": format!("c{n:04}"), "type": kind, "source_id": "src",
            "idempotency_key": format!("key-{n}")}));
    }
}

pub(super) struct Setup {
    settings: Arc<MemoryRepo<IntegrationDoc>>,
    pub(super) brains: Arc<Brains>,
}

pub(super) fn config(global: Option<BrainDeployment>) -> BrainsConfig {
    BrainsConfig { global, ..BrainsConfig::default() }
}

pub(super) fn setup(config: BrainsConfig) -> Setup {
    let settings = Arc::new(MemoryRepo::default());
    let brains = brains_on(config, &settings, &["127.0.0.1", "gbrain.internal"]);
    Setup { settings, brains }
}

/// The server-wide jobs of a carrier with these brains and nothing else.
fn jobs(brains: &Arc<Brains>) -> Arc<ServerJobs> {
    Arc::new(ServerJobs::new(ServerJobsDeps {
        brains: Arc::clone(brains),
        values: Arc::new(MemoryKv::default()),
        leases: Arc::new(MemoryLeaseStore::default()),
        runs: Arc::new(Runs::default()),
        workflows: Arc::new(MemoryRepo::default()),
    }))
}

pub(super) fn brains_on(
    config: BrainsConfig,
    settings: &Arc<MemoryRepo<IntegrationDoc>>,
    internal: &[&str],
) -> Arc<Brains> {
    let teams = MemoryRepo::<Team>::default();
    for (id, name) in [("t-p", "Personal"), ("t-sc", "Supply")] {
        let team = Team { id: id.into(), name: name.into(), created_at: Utc::now() };
        teams.0.lock().unwrap().insert(id.into(), team);
    }
    let deps = BrainDeps {
        settings: Some(settings.clone()),
        teams: Arc::new(teams),
        vault: vault(&["127.0.0.1"]),
        clients: clients(),
        egress: EgressPolicy { allowed_internal_hosts: internal.iter().map(|h| (*h).to_owned()).collect() },
    };
    Arc::new(Brains::new(config, deps).unwrap())
}

fn call(client: &BrainClient, tool: &'static str) -> impl std::future::Future<Output = Result<Value, BrainError>> {
    let client = client.clone();
    async move { client.call(tool, &Object::new(), BrainCall::default()).await }
}

pub(super) fn request(value: Value) -> BrainSettingsRequest {
    serde_json::from_value(value).unwrap()
}

#[tokio::test]
async fn oauth_tokens_are_reused_and_renewed_when_refused() {
    for (method, authorization, form) in [
        (
            TokenAuthMethod::ClientSecretBasic,
            "Basic Y2FycmllcjpzM2NyZXQ=".to_owned(),
            "grant_type=client_credentials&scope=read+executor",
        ),
        (
            TokenAuthMethod::ClientSecretPost,
            String::new(),
            "grant_type=client_credentials&scope=read+executor&client_id=carrier&client_secret=s3cret",
        ),
    ] {
        let fake = Fake::start().await;
        let setup = setup(config(Some(fake.oauth(method))));
        let client = setup.brains.global().client().await.unwrap();
        for _ in 0..2 {
            call(&client, "search").await.unwrap();
        }
        assert_eq!(*fake.state.minted.lock().unwrap(), [(authorization, form.to_owned())]);
        *fake.state.accepts.lock().unwrap() = vec!["oauth-2".into()];
        call(&client, "search").await.unwrap();
        *fake.state.accepts.lock().unwrap() = vec!["none".into()];
        let error = call(&client, "search").await.unwrap_err().to_string();
        assert_eq!(error, "gbrain refused the credential (HTTP 401)");
        assert_eq!(fake.state.minted.lock().unwrap().len(), 3, "one new token per call at most");
    }
}

#[tokio::test]
async fn answers_and_errors_are_read() {
    let fake = Fake::start().await;
    let mut deployment = fake.deployment("key");
    let plain = setup(config(Some(deployment.clone()))).brains.global().client().await.unwrap();
    assert_eq!(call(&plain, "search").await.unwrap(), json!({"ok": true}));
    *fake.state.busy.lock().unwrap() = 1;
    let error = call(&plain, "run_maintenance").await.unwrap_err();
    assert_eq!(error.code.as_deref(), Some("maintenance_busy"));
    assert_eq!(error.data["retry_after_ms"], 10);
    assert!(error.to_string().starts_with("gbrain tool 'run_maintenance' failed: {"), "{error}");
    deployment.tool_prefix = "gb_".into();
    let prefixed = setup(config(Some(deployment))).brains.global().client().await.unwrap();
    assert!(call(&prefixed, "search").await.unwrap_err().to_string().contains("'search'"), "names the plain tool");
    assert_eq!(fake.calls("gb_search").len(), 1);
}

#[tokio::test(start_paused = true)]
async fn an_unreachable_brain_is_tried_twice() {
    let deployment = BrainDeployment { url: "http://127.0.0.1:1/mcp".into(), ..Fake::start().await.deployment("k") };
    let setup = setup(config(Some(deployment)));
    let started = tokio::time::Instant::now();
    let error = call(&setup.brains.global().client().await.unwrap(), "search").await.unwrap_err();
    assert!(error.error.is_transient(), "{error}");
    assert!(started.elapsed() >= Duration::from_secs(1));
    assert!(!error.to_string().contains("127.0.0.1:1/mcp"), "{error}");
}

#[tokio::test]
async fn the_page_says_where_settings_come_from_but_no_secret() {
    let fake = Fake::start().await;
    let setup = setup(config(Some(fake.deployment("env-secret-key"))));
    let brain = setup.brains.global();
    let view = json!(brain.describe().await.unwrap());
    assert_eq!(
        view,
        json!({
            "configured": true, "source": "env", "env_configured": true, "editable": true, "url": fake.url(),
            "tool_prefix": "", "write_namespace": "carrier", "timeout_seconds": 15.0, "auth": {"type": "api_key"},
            "client_secret_ref": null, "brain_id": "global", "allowed_internal_hosts": ["127.0.0.1", "gbrain.internal"],
            "write_prefixes_allowed": [], "grant_signing_key_set": false, "api_key": "deployment", "api_key_ref": null,
            "wake_secret": "deployment", "wake_secret_ref": null, "kms_available": true, "updated_by": null,
            "updated_at": null, "status": "ok", "detail": null,
        })
    );

    let missing = brain.save(&request(json!({"tool_prefix": "x_"})), None).await.unwrap_err();
    assert!(missing.to_string().contains("enter the api key too"), "{missing}");
    let update = json!({"api_key": {"value": "ui-secret-key"}, "wake_secret": {}, "write_namespace": "/carrier/sc/"});
    brain.save(&request(update), Some("admin")).await.unwrap();
    let view = json!(brain.describe().await.unwrap());
    assert_eq!(
        (&view["source"], &view["api_key"], &view["wake_secret"]),
        (&json!("ui"), &json!("encrypted"), &Value::Null)
    );
    assert_eq!((&view["write_namespace"], &view["updated_by"]), (&json!("carrier/sc"), &json!("admin")));
    assert!(!view.to_string().contains("secret-key"));
    call(&brain.client().await.unwrap(), "search").await.unwrap();
    assert_eq!(fake.state.calls.lock().unwrap().last().unwrap().2, "Bearer ui-secret-key");

    let moved = brain.save(&request(json!({"url": "https://other.example/mcp"})), None).await.unwrap_err();
    assert!(moved.to_string().contains("the host changed: re-enter the api key"), "{moved}");
    brain.delete().await.unwrap();
    assert_eq!(json!(brain.describe().await.unwrap())["source"], "env");
}

#[tokio::test]
async fn client_credentials_are_kept_with_the_token_host() {
    let fake = Fake::start().await;
    let setup = setup(config(None));
    let brain = setup.brains.global();
    let token_url = format!("{}/token", fake.server.uri());
    let auth = |changes: Value| {
        let mut auth = json!({"type": "client_credentials", "token_url": token_url, "client_id": "carrier"});
        auth.as_object_mut().unwrap().extend(object(changes));
        request(json!({"url": fake.url(), "auth": auth}))
    };
    let error = brain.save(&auth(json!({})), None).await.unwrap_err();
    assert_eq!(error, Error::Invalid("auth: client_credentials needs a client_secret".into()));
    brain.save(&auth(json!({"client_secret": {"value": "typed-secret"}})), None).await.unwrap();
    let view = json!(brain.describe().await.unwrap());
    assert_eq!(
        view["auth"],
        json!({
            "type": "client_credentials", "token_url": token_url, "client_id": "carrier", "scope": "",
            "auth_method": "client_secret_basic", "client_secret": "encrypted",
        })
    );
    assert_eq!(view["status"], "ok");
    assert!(view.get("client_secret").is_none() && !view.to_string().contains("typed-secret"));
    // Changing something else keeps it; another token host does not.
    brain.save(&request(json!({"timeout_seconds": 20})), None).await.unwrap();
    call(&brain.client().await.unwrap(), "search").await.unwrap();
    let error = brain.save(&auth(json!({"token_url": "https://idp.example/token"})), None).await.unwrap_err();
    assert!(error.to_string().contains("the host changed: re-enter the client secret"), "{error}");
    let error = brain.save(&auth(json!({"token_url": "http://idp.example/token"})), None).await.unwrap_err();
    assert!(error.to_string().contains("EGRESS_ALLOWED_INTERNAL_HOSTS"), "{error}");
}

#[test]
fn addresses_are_checked() {
    let egress = EgressPolicy { allowed_internal_hosts: vec!["gbrain.internal".into()] };
    for url in ["http://gbrain.internal:3131/mcp", "https://brain.example.com/mcp"] {
        assert_eq!(settings::check_url("the URL", url, &egress).unwrap(), url);
    }
    for (url, why) in [
        ("http://brain.example.com/mcp", "EGRESS_ALLOWED_INTERNAL_HOSTS"),
        ("http://10.0.0.5:3131/mcp", "EGRESS_ALLOWED_INTERNAL_HOSTS"),
        ("https://metadata.google.internal/computeMetadata", "metadata"),
        ("https://user:pw@brain.example.com/mcp", "credentials"),
        ("https://brain.example.com/mcp?key=x", "query"),
        ("ftp://brain.example.com/", "http"),
        ("", "required"),
    ] {
        let error = settings::check_url("the URL", url, &egress).unwrap_err().to_string();
        assert!(error.contains(why), "{url}: {error}");
    }
    for bad in ["a//b", "a/b/c/d/e", "-a", "a b", "../x"] {
        assert!(settings::check_namespace(bad).is_err(), "{bad}");
    }
    assert!(settings::check_tool_prefix(&"x".repeat(33)).is_err());
    assert!(settings::check_timeout(0.5).is_err() && settings::check_timeout(f64::NAN).is_err());
}

#[tokio::test]
async fn a_stored_address_the_operator_withdrew_is_refused() {
    let fake = Fake::start().await;
    let first = setup(config(Some(fake.deployment("env"))));
    let update = json!({"url": fake.url(), "api_key": {}, "wake_secret": {}});
    first.brains.global().save(&request(update), None).await.unwrap();
    let later = brains_on(config(Some(fake.deployment("env"))), &first.settings, &[]);
    let brain = later.global();
    assert!(brain.client().await.is_err(), "not the deployment's settings either");
    let view = json!(brain.describe().await.unwrap());
    assert_eq!(view["status"], "unavailable");
    assert!(view["detail"].as_str().unwrap().contains("stored settings refused"), "{view}");
}

fn team_entries(fake: &Fake) -> BTreeMap<String, BrainDeployment> {
    let named = BrainDeployment { write_namespace: "carrier/sc".into(), ..fake.deployment("key-sc") };
    let broken = BrainDeployment { url: String::new(), ..fake.deployment("x") };
    BTreeMap::from([
        ("t-p".to_owned(), fake.deployment("key-personal")),
        ("Supply".to_owned(), named),
        ("Broken".to_owned(), broken),
    ])
}

#[tokio::test]
async fn teams_use_their_own_brain_or_the_global_one() {
    let fake = Fake::start().await;
    let teams = team_entries(&fake);
    let setup = setup(BrainsConfig { teams, ..config(Some(fake.deployment("key-global"))) });
    let brains = &setup.brains;
    for (team, expected) in [(Some("t-p"), "t-p"), (Some("t-sc"), "t-sc"), (Some("t-x"), "global"), (None, "global")] {
        assert_eq!(brains.resolve(team).await.id(), expected);
    }
    assert_eq!(brains.write_namespace(Some("t-sc")).await.as_deref(), Some("carrier/sc"));
    assert_eq!(brains.write_namespace(None).await.as_deref(), Some("carrier"));
    let own = BrainRef::from("t-p");
    assert_eq!(brains.for_step(Some("t-p"), &own).await.unwrap().id(), "t-p");
    assert_eq!(brains.for_step(Some("t-p"), &BrainRef::Global).await.unwrap().id(), "global");
    for team in [None, Some("t-sc")] {
        let error = brains.for_step(team, &own).await.err().unwrap();
        assert!(error.to_string().contains("is not this workflow's"), "{error}");
    }

    let all = json!(brains.list(None).await.unwrap());
    let ids: Vec<_> = all.as_array().unwrap().iter().map(|b| b["id"].as_str().unwrap()).collect();
    assert_eq!(ids, ["global", "t-p", "t-sc"]);
    assert_eq!(
        all[2],
        json!({
            "id": "t-sc", "scope": "team", "team_id": "t-sc", "team_name": "Supply", "name": "Supply", "source": "env",
            "status": "ok", "detail": null, "write_namespace": "carrier/sc",
        })
    );
    assert_eq!(all[0]["name"], "Default");
    let own = brains.list(Some(&["t-p".to_owned()])).await.unwrap();
    assert_eq!(own.len(), 2);
}

#[tokio::test]
async fn a_teams_settings_are_worthless_to_another_team() {
    let fake = Fake::start().await;
    let setup = setup(config(Some(fake.deployment("key-global"))));
    let team = setup.brains.team("t-p").await;
    let view = json!(team.describe().await.unwrap());
    assert_eq!((&view["team_name"], &view["inherits_global"]), (&json!("Personal"), &json!(true)));
    assert_eq!((&view["configured"], &view["status"]), (&json!(false), &json!("not_configured")));

    let update = json!({"url": fake.url(), "api_key": {"value": "key-ui"}});
    team.save(&request(update), None).await.unwrap();
    assert_eq!(setup.brains.resolve(Some("t-p")).await.id(), "t-p");
    let mut stolen = setup.settings.get("gbrain:team:t-p").await.unwrap().unwrap();
    stolen.id = "gbrain:team:t-sc".into();
    setup.settings.put(&stolen).await.unwrap();
    let other = setup.brains.team("t-sc").await;
    assert_eq!(json!(other.status().await)["status"], "unavailable");
    assert_eq!(setup.brains.resolve(Some("t-sc")).await.id(), "global");
}

#[tokio::test]
async fn an_unusable_team_entry_is_left_out_and_a_global_one_is_an_error() {
    let fake = Fake::start().await;
    let oauth = |change: fn(&mut OAuthClient)| {
        let mut entry = fake.oauth(TokenAuthMethod::ClientSecretBasic);
        if let BrainAuth::ClientCredentials(client) = &mut entry.auth {
            change(client);
        }
        entry
    };
    let slow = BrainDeployment { timeout: Duration::from_secs(121), ..fake.deployment("k") };
    for (entry, usable) in [
        (oauth(|_| {}), true),
        (oauth(|client| client.client_id = " ".into()), false),
        (oauth(|client| client.token_url = "ftp://x".into()), false),
        (oauth(|client| client.scope = "s".repeat(513)), false),
        (slow, false),
    ] {
        let teams = [("t-p".to_owned(), entry)].into();
        let setup = setup(BrainsConfig { teams, ..config(None) });
        assert_eq!(setup.brains.any_configured().await, usable);
    }
    let deps = BrainDeps {
        settings: None,
        teams: Arc::new(MemoryRepo::<Team>::default()),
        vault: vault(&[]),
        clients: clients(),
        egress: EgressPolicy::default(),
    };
    let error = Brains::new(config(Some(oauth(|client| client.client_id.clear()))), deps).err().unwrap();
    assert!(error.to_string().contains("client_id"), "{error}");
}

#[tokio::test]
async fn any_brain_counts_as_configured() {
    let fake = Fake::start().await;
    let empty = setup(config(None));
    assert!(!empty.brains.any_configured().await);
    let update = json!({"url": fake.url(), "api_key": {}});
    empty.brains.team("t-sc").await.save(&request(update), None).await.unwrap();
    assert!(empty.brains.any_configured().await);
    let deployed = setup(BrainsConfig { teams: team_entries(&fake), ..config(None) });
    assert!(deployed.brains.any_configured().await);
}

#[tokio::test]
async fn maintenance_runs_until_done_and_waits_out_a_busy_brain() {
    let fake = Fake::start().await;
    let setup = setup(config(Some(fake.deployment("k"))));
    *fake.state.busy.lock().unwrap() = 1;
    let step = json!({"id": "sync", "type": "gbrain_maintenance", "phase": "sync", "source_id": "{src}"});
    let node = build(&BrainMaintenanceStep::new(jobs(&setup.brains)), step, json!([])).unwrap();
    let state = json!({"src": "repo-1"});
    let Ok(NodeOutcome::Again { after, scratch, .. }) = run(&node, state.clone()).await else { panic!("not busy") };
    // What gbrain asked for, but at least half a second.
    assert_eq!(after, Duration::from_millis(500));
    let update = done(node.run(NodeContext { scratch: Some(scratch), ..context(state) }).await);
    assert_eq!(
        update["sync"],
        json!({
            "ok": true, "phase": "sync", "brain": "global", "done": true, "batches": 3, "cursor": null,
            "stats": {"processed": 30, "written": 0, "skipped": 0, "errors": 0}, "spent_usd": 1.2, "busy_waits": 1,
            "stopped": null,
        })
    );
    let calls = fake.calls("run_maintenance");
    let keys: Vec<_> = calls.iter().map(|c| c["idempotency_key"].as_str().unwrap()).collect();
    assert_eq!(keys[0], keys[1], "the same batch again");
    assert!(keys[1] != keys[2] && keys[2] != keys[3]);
    assert!(calls.iter().all(|c| c["source_id"] == "repo-1" && !c.contains_key("max_usd")));
    let seen = fake.state.calls.lock().unwrap();
    assert!(seen.iter().all(|call| call.3 == "run-1"), "gbrain's audit log names the run");
}

/// The batches done before the lock was taken are kept, and a brain that stays
/// busy is given up.
#[tokio::test]
async fn a_busy_brain_is_asked_again_with_the_progress_so_far() {
    let fake = Fake::start().await;
    let setup = setup(config(Some(fake.deployment("k"))));
    let step = json!({"id": "s", "type": "gbrain_maintenance", "phase": "sync"});
    let node = build(&BrainMaintenanceStep::new(jobs(&setup.brains)), step, json!([])).unwrap();
    let progress = json!({"busy": 0, "outcome": {
        "phase": "sync", "done": false, "batches": 2, "cursor": "c2", "spent_usd": 0.8, "busy_waits": 0,
        "stats": {"processed": 20, "written": 0, "skipped": 0, "errors": 0}, "stopped": null}});
    let look = |scratch: Value| node.run(NodeContext { scratch: Some(scratch), ..context(json!({})) });
    *fake.state.busy.lock().unwrap() = 21;
    let mut scratch = progress;
    for waits in 1..=20 {
        let Ok(NodeOutcome::Again { scratch: next, .. }) = look(scratch).await else { panic!("not busy") };
        assert_eq!((&next["busy"], &next["outcome"]["batches"]), (&json!(waits), &json!(2)));
        scratch = next;
    }
    assert!(fatal(look(scratch.clone()).await).contains("maintenance_busy"));
    let update = done(look(scratch).await);
    assert_eq!((&update["s"]["batches"], &update["s"]["busy_waits"]), (&json!(3), &json!(20)));
}

#[tokio::test]
async fn maintenance_stops_at_its_limits() {
    let fake = Fake::start().await;
    let setup = setup(config(Some(fake.deployment("k"))));
    for (limits, batches, stopped) in [
        (json!({"max_usd": "{budget}", "max_usd_per_batch": 0.5}), 3, json!("max_usd")),
        (json!({"max_batches": 2}), 2, json!("max_batches")),
        (json!({"until_done": false}), 1, Value::Null),
    ] {
        let mut step = json!({"id": "s", "type": "gbrain_maintenance", "phase": "embed"});
        step.as_object_mut().unwrap().extend(object(limits));
        let node = build(&BrainMaintenanceStep::new(jobs(&setup.brains)), step, json!([])).unwrap();
        let update = done(run(&node, json!({"budget": 1.0})).await);
        assert_eq!((&update["s"]["batches"], &update["s"]["stopped"]), (&json!(batches), &stopped));
        assert_eq!(update["s"]["done"], false);
    }
    let calls = fake.calls("run_maintenance");
    let budgets: Vec<_> = calls[..3].iter().map(|c| c["max_usd"].as_f64().unwrap()).collect();
    assert!((budgets[0] - 0.5).abs() < 1e-9 && (budgets[2] - 0.2).abs() < 1e-9, "{budgets:?}");
}

#[tokio::test]
async fn steps_say_what_is_wrong() {
    let fake = Fake::start().await;
    let good = setup(config(Some(fake.deployment("k")))).brains;
    let refused = |kind: &dyn StepType, step: Value| build(kind, step, json!([])).err().unwrap().to_string();
    let call = BrainCallStep::new(jobs(&good));
    let error = refused(&call, json!({"id": "x", "type": "gbrain_call", "operation": "delete_page"}));
    assert!(error.contains("step 'x': gbrain operation 'delete_page' is not allowed"), "{error}");
    let error = refused(&BrainMaintenanceStep::new(jobs(&good)), json!({"id": "x", "type": "gbrain_maintenance"}));
    assert!(error.contains("needs a phase"), "{error}");
    assert!(refused(&BrainNextItemStep, json!({"id": "x", "type": "gbrain_next_item"})).contains("needs items"));
    let trigger = json!({"id": "x", "type": "gbrain_events", "poll_interval_s": 1});
    assert!(refused(&GBRAIN_TRIGGER, trigger).contains("at least 5"));

    let none = setup(config(None)).brains;
    let mut step = json!({"id": "s", "type": "gbrain_call", "operation": "search"});
    let node = build(&BrainCallStep::new(jobs(&none)), step.clone(), json!([])).unwrap();
    let error = fatal(run(&node, json!({})).await);
    assert_eq!(error, "gbrain_call failed: gbrain brain 'global' is not configured");
    step["ignore_errors"] = json!(true);
    let node = build(&BrainCallStep::new(jobs(&none)), step, json!([])).unwrap();
    let Ok(NodeOutcome::SoftFailed { update, .. }) = run(&node, json!({})).await else { panic!() };
    assert_eq!((&update["s"]["ok"], &update["s"]["operation"]), (&json!(false), &json!("search")));

    let only = BrainsConfig { call_operations: vec!["whoami".into()], ..config(None) };
    let error =
        refused(&BrainCallStep::new(jobs(&setup(only).brains)), json!({"id": "s", "type": "x", "operation": "search"}));
    assert!(error.contains("(allowed: whoami;"), "{error}");
}

#[tokio::test]
async fn an_agentic_loop_submits_each_item_once_within_its_budget() {
    let fake = Fake::start().await;
    *fake.state.items.lock().unwrap() = (0..4).map(|n| json!({"item_id": format!("i{n}"), "max_usd": 0.6})).collect();
    let brains = setup(config(Some(fake.deployment("k")))).brains;
    let call = BrainCallStep::new(jobs(&brains));
    let plan = json!({"id": "plan", "type": "gbrain_call", "operation": "plan_maintenance",
        "arguments": {"phase": "synthesize"}});
    let next = json!({"id": "next", "type": "gbrain_next_item", "items": "{plan.result.items}", "max_usd": 1.5,
        "output_key": "item"});
    let submit = json!({"id": "submit", "type": "gbrain_call", "operation": "submit_maintenance_result",
        "arguments": {"phase": "synthesize", "item_id": "{item.item_id}", "result": "{item_result}"}});
    let plan = build(&call, plan, json!([])).unwrap();
    let next = build(&BrainNextItemStep, next, json!([])).unwrap();
    let submit = build(&call, submit, json!([])).unwrap();
    let mut state = done(run(&plan, json!({})).await);
    for _ in 0..5 {
        state.extend(done(run(&next, state.clone().into()).await));
        if state["item"].is_null() {
            break;
        }
        state.insert("item_result".into(), json!({"summary": state["item"]["item_id"]}));
        state.extend(done(run(&submit, state.clone().into()).await));
    }
    // 0.6 + 0.6 fits into 1.5, a third would not.
    assert_eq!(
        state["_gbrain_items_next"],
        json!({"index": 2, "total": 4, "budget_used_usd": 1.2, "stopped": "max_usd"})
    );
    let submitted = fake.calls("submit_maintenance_result");
    assert_eq!(submitted.iter().map(|s| s["item_id"].clone()).collect::<Vec<_>>(), ["i0", "i1"]);
    assert_eq!(submitted[0]["result"], json!({"summary": "i0"}));
    assert_ne!(submitted[0]["idempotency_key"], submitted[1]["idempotency_key"]);
}

struct Outbox {
    fake: Fake,
    starter: Arc<Starter>,
    store: Arc<MemoryKv>,
    workflows: Arc<MemoryRepo<WorkflowDefinition>>,
    events: Arc<BrainEvents>,
}

impl Outbox {
    async fn new(trigger: Value) -> Self {
        let fake = Fake::start().await;
        let brains = setup(config(Some(fake.deployment("k")))).brains;
        let mut step = json!({"id": "on_change", "type": "gbrain_events"});
        step.as_object_mut().unwrap().extend(object(trigger));
        let workflows = Arc::new(MemoryRepo::default());
        workflows.put(&workflow(json!([step]))).await.unwrap();
        let (starter, store) = (Arc::new(Starter::default()), Arc::new(MemoryKv::default()));
        let events = BrainEvents::new(jobs(&brains), workflows.clone(), starter.clone(), store.clone());
        Self { fake, starter, store, workflows, events: Arc::new(events) }
    }

    /// A pass long after the last one.
    async fn poll(&self) -> Value {
        for key in self.store.keys("gbrain").await.unwrap() {
            let mut state = self.store.get("gbrain", &key).await.unwrap().unwrap();
            state["polled_at_ms"] = json!(0);
            self.store.set("gbrain", &key, state, None).await.unwrap();
        }
        PollEventsJob::new(self.events.clone()).run(Object::new()).await.unwrap()
    }

    fn started(&self) -> Vec<String> {
        self.starter.requests().into_iter().filter_map(|r| r.trigger_message_id).collect()
    }
}

#[tokio::test]
async fn each_new_event_starts_one_run() {
    let outbox = Outbox::new(json!({"types": ["source_changed"]})).await;
    outbox.fake.add_event("source_changed");
    assert_eq!(outbox.poll().await, json!({"triggers": 1, "polled": 1, "started": 0, "errors": 0}));
    outbox.fake.add_event("source_changed");
    outbox.fake.add_event("embed_backlog");
    outbox.fake.add_event("source_changed");
    let pass = PollEventsJob::new(outbox.events.clone()).run(Object::new()).await.unwrap();
    assert_eq!(pass["polled"], 0, "its interval has not passed");
    assert_eq!(outbox.poll().await["started"], 2);
    assert_eq!(outbox.poll().await["started"], 0);
    assert_eq!(outbox.started(), ["gbrain:key-2", "gbrain:key-4"]);
    let request = &outbox.starter.requests()[0];
    assert_eq!(request.user_request, "gbrain event source_changed (source src)");
    assert_eq!(request.state["trigger_payload"]["id"], "ev-2");
    assert_eq!(
        request.state["trigger_info"],
        json!({
        "source": "gbrain", "type": "source_changed", "event_id": "ev-2", "event_key": "key-2",
        "brain": "global", "step_id": "on_change"})
    );
}

#[tokio::test]
async fn a_failed_start_is_tried_again() {
    let outbox = Outbox::new(json!({"start_from": "earliest"})).await;
    outbox.fake.add_event("facts_pending");
    outbox.fake.add_event("facts_pending");
    *outbox.starter.refuse.lock().unwrap() = Some(Error::Unavailable("database down".into()));
    assert_eq!(outbox.poll().await["errors"], 1);
    *outbox.starter.refuse.lock().unwrap() = None;
    assert_eq!(outbox.poll().await["started"], 2);
}

#[tokio::test]
async fn triggers_are_forgotten_with_their_workflow_only() {
    let outbox = Outbox::new(json!({})).await;
    outbox.poll().await;
    let mut workflow = outbox.workflows.get("wf").await.unwrap().unwrap();
    workflow.enabled = false;
    outbox.workflows.put(&workflow).await.unwrap();
    assert_eq!(outbox.poll().await["triggers"], 0);
    assert_eq!(outbox.store.keys("gbrain").await.unwrap(), ["events:wf:on_change"]);
    outbox.workflows.delete("wf").await.unwrap();
    outbox.poll().await;
    assert!(outbox.store.keys("gbrain").await.unwrap().is_empty());
}

#[tokio::test]
async fn a_signed_wake_reads_the_outbox_now() {
    let outbox = Outbox::new(json!({"start_from": "earliest"})).await;
    outbox.poll().await;
    outbox.fake.add_event("facts_pending");
    let now = Utc::now().timestamp();
    let wake = |time: i64, nonce: &str, body: &str, secret: &str| {
        let time = time.to_string();
        let signature = signature::sign(secret, format!("{time}.{nonce}.{body}").as_bytes());
        let (events, nonce, body) = (outbox.events.clone(), nonce.to_owned(), body.to_owned());
        async move {
            let headers = WakeHeaders { timestamp: Some(&time), nonce: Some(&nonce), signature: Some(&signature) };
            events.accept_wake(headers, body.as_bytes()).await
        }
    };
    let long = "n".repeat(129);
    for (time, nonce, body, secret, expected) in [
        (now, "n1", "{}", "wrong", "invalid wake signature"),
        (now - 301, "n1", "{}", "wake", "outside the 300 s window"),
        (now, &*long, "{}", "wake", "too long"),
        (now, "n1", "[]", "wake", "must be a JSON object"),
        (now, "n1", "{", "wake", "not JSON"),
        (now, "n1", r#"{"brain_id": "t-p"}"#, "wake", "invalid wake signature"),
    ] {
        let error = wake(time, nonce, body, secret).await.unwrap_err().to_string();
        assert!(error.contains(expected), "{error}");
    }
    let missing = outbox.events.accept_wake(WakeHeaders::default(), b"{}").await.unwrap_err();
    assert!(matches!(missing, Error::Unauthorized(_)));

    let accepted = wake(now, "n1", r#"{"brain_id": "global"}"#, "wake").await.unwrap();
    assert_eq!(json!(accepted), json!({"accepted": true, "brain_id": "global", "triggers": 1}));
    let again = wake(now, "n1", r#"{"brain_id": "global"}"#, "wake").await.unwrap_err();
    assert!(again.to_string().contains("already used"), "{again}");
    for _ in 0..100 {
        if !outbox.started().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(outbox.started(), ["gbrain:key-1"]);
}

fn grant(access: GrantedBrain, team: &str, prefixes: &[&str]) -> BrainGrant {
    BrainGrant {
        envelope: Envelope { run_id: "r1".into(), agent_id: "dev".into(), ..Envelope::default() },
        workflow_id: "wf".into(),
        team_id: team.into(),
        access,
        write_prefixes: prefixes.iter().map(|p| (*p).to_owned()).collect(),
    }
}

#[tokio::test]
async fn agents_reach_their_teams_brain_with_the_tools_of_their_grant() {
    let fake = Fake::start().await;
    let teams = team_entries(&fake);
    let brains = setup(BrainsConfig { teams, ..config(Some(fake.deployment("key-global"))) }).brains;
    let reader = BrainSession::new(brains.clone(), grant(GrantedBrain::Read, "", &[]));
    assert_eq!(reader.list_tools().await.unwrap().len(), 5);
    let error = reader.call_tool("brain_put_page", Object::new()).await.unwrap_err();
    assert_eq!(error, Error::Forbidden("Tool not granted: brain_put_page".into()));
    reader.call_tool("brain_search", object(json!({"query": "x", "limit": 500}))).await.unwrap();
    assert_eq!(fake.calls("search"), [object(json!({"query": "x", "limit": 50}))]);
    assert!(reader.call_tool("brain_search", Object::new()).await.unwrap_err().to_string().contains("'query'"));

    let writer = BrainSession::new(brains, grant(GrantedBrain::Write, "t-sc", &[]));
    assert_eq!(writer.list_tools().await.unwrap().len(), 7);
    let page = json!({"slug": "notes/a", "content": "text", "reason": " because "});
    writer.call_tool("brain_put_page", object(page)).await.unwrap();
    let mut written = fake.calls("put_page").remove(0);
    assert!(written.remove("request_id").is_some());
    assert_eq!(
        Value::Object(written),
        json!({
            "slug": "carrier/sc/notes/a", "content": "text", "content_origin": "inferred",
            "reason": "carrier run=r1 workflow=wf agent=dev: because",
        })
    );
    let calls = fake.state.calls.lock().unwrap();
    let senders: Vec<_> = calls.iter().map(|c| (c.2.as_str(), c.3.as_str())).collect();
    assert_eq!(senders, [("Bearer key-global", "r1"), ("Bearer key-sc", "r1")]);
}

#[test]
fn pages_land_where_the_agent_was_told() {
    let list = |items: &[&str]| items.iter().map(|i| (*i).to_owned()).collect::<Vec<_>>();
    let prefix = list(&["wiki/people/alice/"]);
    let allowed = list(&["wiki/people/"]);
    for (slug, namespace, expected) in [
        ("notes/a", "carrier", "carrier/notes/a"),
        ("carrier/notes/a", "carrier", "carrier/notes/a"),
        ("carrierx/a", "carrier", "carrier/carrierx/a"),
        ("carrier/sc/a", "carrier/sc", "carrier/sc/a"),
        ("wiki/people/alice/bio", "carrier", "wiki/people/alice/bio"),
        ("wiki/people/bob/bio", "carrier", "carrier/wiki/people/bob/bio"),
    ] {
        assert_eq!(write_slug(slug, namespace, &prefix, &allowed).unwrap(), expected);
    }
    for bad in ["", "/a", "a/../b", "a//b", "a\\b", "a/."] {
        assert!(write_slug(bad, "carrier", &prefix, &allowed).is_err(), "{bad}");
    }
    let withdrawn = write_slug("wiki/people/alice/bio", "carrier", &prefix, &list(&["kb/x/"])).unwrap_err();
    assert!(withdrawn.to_string().contains("no longer allowed"), "{withdrawn}");
}

#[test]
fn a_secret_of_a_request_is_not_shown() {
    let update =
        request(json!({"api_key": {"value": "hidden"}, "auth": {"scope": null, "client_secret": {"value": "hidden"}}}));
    assert!(!format!("{update:?}").contains("hidden"));
    assert!(update.auth.unwrap().client_secret.as_ref().map(SecretInput::text).is_some());
}
