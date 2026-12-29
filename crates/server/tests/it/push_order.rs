//! A change of an item from a repository is pushed only when nothing can
//! refuse it any more: a push cannot be taken back.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use carrier_core::model::{AgentDefinition, Caller, Visibility, WorkflowDefinition};
use carrier_core::ports::Repository;
use carrier_core::{json, Object, Result, Value};
use carrier_server::app::{Base, Extensions, ManagedItems, Plugin};

use crate::access::{Guarded, ADMINS_WRITE};

type Agents = Arc<dyn Repository<AgentDefinition>>;
type Workflows = Arc<dyn Repository<WorkflowDefinition>>;

/// A repository that takes everything, and what it was given.
#[derive(Clone, Default)]
struct Origin {
    pushed: Arc<Mutex<Vec<String>>>,
    stored: Arc<Mutex<Option<(Agents, Workflows)>>>,
    /// Done by someone else while the push is under way.
    meanwhile: Arc<Mutex<Option<Value>>>,
}

impl Origin {
    fn push(&self, what: String) -> Result<()> {
        self.pushed.lock().unwrap().push(what);
        Ok(())
    }

    fn take(&self) -> Vec<String> {
        std::mem::take(&mut *self.pushed.lock().unwrap())
    }

    fn repositories(&self) -> (Agents, Workflows) {
        self.stored.lock().unwrap().clone().unwrap()
    }

    /// Store it as a sync of the repository would.
    async fn sync(&self, kind: &str, item: Value) {
        let mut item = item;
        item["source"] = json!({ "repo_id": "r", "path": "x.yaml", "commit": "1", "blob": "1" });
        let (agents, workflows) = self.repositories();
        match kind {
            "agents" => agents.put(&serde_json::from_value(item).unwrap()).await.unwrap(),
            _ => workflows.put(&serde_json::from_value(item).unwrap()).await.unwrap(),
        }
    }
}

#[async_trait]
impl ManagedItems for Origin {
    async fn saving_agent(
        &self,
        _: &Caller,
        _: &AgentDefinition,
        new: &mut AgentDefinition,
        _: Option<Visibility>,
    ) -> Result<bool> {
        self.push(format!("agent {}", new.id)).map(|()| true)
    }
    async fn deleting_agent(&self, _: &Caller, stored: &AgentDefinition) -> Result<()> {
        self.push(format!("no agent {}", stored.id))
    }
    async fn saving_workflow(
        &self,
        _: &Caller,
        _: &WorkflowDefinition,
        new: &mut WorkflowDefinition,
        _: Option<Visibility>,
    ) -> Result<bool> {
        let change = self.meanwhile.lock().unwrap().take();
        if let Some(Value::Object(change)) = change {
            let (_, workflows) = self.repositories();
            let current = workflows.get(&new.id).await?.unwrap();
            let mut fields: Object = serde_json::from_value(json!(current)).unwrap();
            fields.extend(change);
            workflows.put(&serde_json::from_value(fields.into()).unwrap()).await?;
        }
        self.push(format!("workflow {}", new.id)).map(|()| true)
    }
    async fn deleting_workflow(&self, _: &Caller, stored: &WorkflowDefinition) -> Result<()> {
        self.push(format!("no workflow {}", stored.id))
    }
}

#[async_trait]
impl Plugin for Origin {
    async fn extend(&self, base: &Base) -> Result<Extensions> {
        *self.stored.lock().unwrap() = Some((Arc::clone(&base.agents), Arc::clone(&base.workflows)));
        Ok(Extensions { managed: Some(Arc::new(self.clone())), ..Extensions::default() })
    }
}

fn step(more: Value) -> Value {
    let mut step = json!({ "id": "s" });
    step.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
    json!([step])
}

async fn setup() -> (Guarded, Origin) {
    let origin = Origin::default();
    let guarded = Guarded::with(&ADMINS_WRITE, vec![Box::new(origin.clone())]).await;
    let of_ann =
        |id: &str, visibility: &str| json!({ "id": id, "name": id, "owner_id": "ann", "visibility": visibility });
    let with = |mut item: Value, more: Value| {
        item.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        item
    };
    for item in
        [of_ann("a", "public"), of_ann("mine", "private"), with(of_ann("own", "public"), json!({ "builtin": true }))]
    {
        origin.sync("agents", item).await;
    }
    let uses_a = step(json!({ "type": "claude-agent", "agent_id": "a", "prompt": "x" }));
    for item in [
        of_ann("w", "public"),
        of_ann("narrow", "private"),
        with(of_ann("fixed", "public"), json!({ "readonly": true })),
        with(of_ann("user-of-a", "public"), json!({ "steps": uses_a })),
        // Somebody else's, which ann does not see.
        with(of_ann("hidden", "private"), json!({ "owner_id": "bob" })),
    ] {
        origin.sync("workflows", item).await;
    }
    let root = guarded.token("root", "ADMIN");
    let source = json!({ "id": "shop", "name": "Shop", "base_url": "https://shop.example.com", "visibility": "private",
        "operations": [{ "name": "list", "path": "/o" }, { "name": "add", "path": "/o", "method": "POST" }] });
    guarded.call(Some(&root), "POST", "/api/v1/datasources", source).await.expect(201);
    let grant = json!({ "grantee_type": "workflow", "grantee_id": "narrow", "access": "read" });
    guarded.call(Some(&root), "POST", "/api/v1/datasources/shop/grants", grant).await.expect(201);
    (guarded, origin)
}

#[tokio::test]
async fn nothing_that_is_refused_was_pushed() {
    let (guarded, origin) = setup().await;
    let agent = |id: &str| format!("/api/v1/agents/{id}");
    let workflow = |id: &str| format!("/api/v1/workflows/{id}");
    let named = |more: Value| {
        let mut body = json!({ "name": "New" });
        body.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        body
    };
    let calls = |id: &str| named(json!({ "steps": step(json!({ "type": "workflow", "workflow_id": id })) }));
    let reads = |operation: &str| {
        named(json!({ "steps": step(json!({ "type": "data_source", "source": "shop", "operation": operation })) }))
    };
    let cases = [
        // Not there, or not to be seen.
        ("ann", "PUT", workflow("none"), named(json!({})), 404, "not found"),
        ("bob", "PUT", workflow("narrow"), named(json!({})), 404, "not found"),
        ("bob", "PUT", agent("mine"), named(json!({})), 404, "not found"),
        ("bob", "DELETE", workflow("narrow"), json!({}), 404, "not found"),
        // Not up to any person.
        ("ann", "PUT", agent("own"), named(json!({})), 403, "built into carrier"),
        ("ann", "PUT", format!("{}/addons", agent("own")), json!({ "addons": [] }), 403, "built into carrier"),
        ("ann", "DELETE", agent("own"), json!({}), 403, "built into carrier"),
        ("ann", "PUT", workflow("fixed"), named(json!({})), 403, "read-only"),
        ("ann", "DELETE", workflow("fixed"), json!({}), 403, "read-only"),
        // Not up to this one.
        ("bob", "PUT", workflow("w"), named(json!({})), 403, "Only the owner"),
        ("bob", "PUT", agent("a"), named(json!({})), 403, "Only the owner"),
        (
            "bob",
            "PUT",
            format!("{}/addons", agent("a")),
            json!({ "addons": [{ "type": "mcp", "name": "x" }] }),
            403,
            "Only the owner",
        ),
        ("bob", "DELETE", workflow("w"), json!({}), 403, "Only the owner"),
        ("bob", "DELETE", agent("a"), json!({}), 403, "Only the owner"),
        // What the change itself says.
        (
            "ann",
            "PUT",
            workflow("w"),
            named(json!({ "steps": step(json!({ "type": "no-such-type" })) })),
            422,
            "no-such-type",
        ),
        ("ann", "PUT", agent("a"), named(json!({ "helm_values": { "x": 1 } })), 403, "admin permission"),
        (
            "ann",
            "PUT",
            agent("a"),
            named(json!({ "default_runtime": "runner", "runner_id": "nowhere" })),
            400,
            "'nowhere' not found",
        ),
        // Who is to see it.
        ("ann", "PUT", workflow("w"), named(json!({ "visibility": "team", "team_id": "blue" })), 403, "own team"),
        ("ann", "PUT", workflow("w"), named(json!({ "visibility": "team" })), 422, "not in a team"),
        (
            "root",
            "PUT",
            workflow("w"),
            named(json!({ "visibility": "team", "team_id": "blue" })),
            422,
            "'blue' not found",
        ),
        ("ann", "PUT", agent("a"), named(json!({ "visibility": "private" })), 409, "uses it"),
        // What it uses.
        ("ann", "PUT", workflow("w"), calls("hidden"), 422, "'hidden' not found"),
        ("ann", "PUT", workflow("w"), calls("narrow"), 422, "cannot use private workflow 'narrow'"),
        ("ann", "PUT", workflow("w"), reads("list"), 422, "'shop' not found"),
        ("ann", "PUT", workflow("narrow"), reads("add"), 422, "only read access"),
    ];
    for (user, method, path, body, status, text) in cases {
        let token = guarded.token(user, if user == "root" { "ADMIN" } else { "WRITER" });
        let reply = guarded.call(Some(&token), method, &path, body.clone()).await;
        let about = format!("{user} {method} {path} {body}: {}", String::from_utf8_lossy(&reply.bytes));
        assert_eq!(reply.status.as_u16(), status, "{about}");
        assert!(String::from_utf8_lossy(&reply.bytes).contains(text), "{about}");
        assert_eq!(origin.take(), [""; 0], "{about}");
    }

    // The same requests without what is wrong with them.
    let ann = guarded.token("ann", "WRITER");
    for (method, path, body, status, pushed) in [
        ("PUT", workflow("w"), calls("user-of-a"), 200, "workflow w"),
        ("PUT", workflow("narrow"), reads("list"), 200, "workflow narrow"),
        ("PUT", agent("a"), named(json!({})), 200, "agent a"),
        ("DELETE", agent("mine"), json!({}), 204, "no agent mine"),
        ("DELETE", workflow("w"), json!({}), 204, "no workflow w"),
    ] {
        guarded.call(Some(&ann), method, &path, body).await.expect(status);
        assert_eq!(origin.take(), [pushed]);
    }
}

/// Someone switches the workflow off while a new name for it is pushed.
#[tokio::test]
async fn a_change_made_during_the_push_is_kept() {
    let (guarded, origin) = setup().await;
    let ann = guarded.token("ann", "WRITER");
    let path = "/api/v1/workflows/w";
    *origin.meanwhile.lock().unwrap() = Some(json!({ "enabled": false }));
    guarded.call(Some(&ann), "PUT", path, json!({ "name": "New" })).await.expect(200);
    let stored = guarded.call(Some(&ann), "GET", path, json!({})).await.expect(200);
    assert_eq!((&stored["name"], &stored["enabled"]), (&json!("New"), &json!(false)));
    assert_eq!(origin.take(), ["workflow w"]);

    // Both named it: whoever comes second is told.
    *origin.meanwhile.lock().unwrap() = Some(json!({ "name": "Theirs" }));
    let refused = guarded.call(Some(&ann), "PUT", path, json!({ "name": "Mine" })).await.expect(409);
    assert!(refused["detail"].as_str().unwrap().contains("name"), "{refused}");
}
