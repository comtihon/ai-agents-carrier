use carrier_auth::grants::{DatasourceGrant, Envelope};
use carrier_core::ports::{DataSourceCall, DataSources};
use wiremock::ResponseTemplate;

use super::*;

fn granted(operations: &[&str]) -> DatasourceGrant {
    DatasourceGrant {
        envelope: Envelope { run_id: "r1".into(), agent_id: "a1".into(), ..Envelope::default() },
        grants: [("crm".to_owned(), operations.iter().map(|o| (*o).to_owned()).collect())].into(),
    }
}

#[tokio::test]
async fn an_agent_sees_and_calls_what_it_was_granted() {
    let server = crm().await;
    let world = Setup::default().build();
    world.put(crm_source(&server, json!({"description": "Customers"}))).await;
    let tools = world.tools();
    let grant = granted(&["list"]);
    let listed = tools.list(Some(&grant)).await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(
        (listed[0].name.as_str(), listed[0].description.as_str()),
        ("ds_crm_list", "CRM — list [GET · READ]. All rows Customers")
    );
    let all = tools.list(None).await.unwrap();
    let drop = all.iter().find(|t| t.name == "ds_crm_drop").unwrap();
    assert!(drop.description.starts_with("CRM — drop [DELETE · WRITE]."));
    assert_eq!(
        drop.input_schema,
        json!({"type": "object", "properties": {"id": {"type": "string"}}, "required": ["id"]})
    );
    assert!(tools.list(Some(&granted(&[]))).await.unwrap().is_empty());

    let rows = tools.call(Some(&grant), "ds_crm_list", Object::new()).await.unwrap();
    assert_eq!(rows, ToolAnswer::Json(json!([{"id": 1}, {"id": 2}])));
    let refused = tools.call(Some(&grant), "ds_crm_drop", object(json!({"id": "1"}))).await;
    assert!(matches!(refused, Err(Error::Forbidden(why)) if why == "Operation not granted: ds_crm_drop"));
}

#[tokio::test]
async fn a_destructive_tool_waits_for_a_decision() {
    for (approve, deletes) in [(false, 0), (true, 1)] {
        let server = crm().await;
        let world = Setup { approve, ..Setup::default() }.build();
        world.put(crm_source(&server, json!({}))).await;
        world.store.runs().create(&Run::new("r1", "w1", "go")).await.unwrap();
        let answer =
            world.tools().call(Some(&granted(&["drop"])), "ds_crm_drop", object(json!({"id": "7"}))).await.unwrap();
        let expected = if approve {
            json!({"done": "/rows/7"})
        } else {
            json!({
                "error": "Refused: deleting 1 row(s) via 'crm.drop' was not approved (rejected).",
                "approval_case_id": "case-1", "approval_status": "rejected", "reason": "because",
            })
        };
        assert_eq!(answer, ToolAnswer::Json(expected));
        let asked = world.around.asked.lock().unwrap()[0].clone();
        assert_eq!((asked.workflow_id.as_str(), asked.run_id.as_str(), asked.agent_id.as_str()), ("w1", "r1", "a1"));
        assert_eq!(seen(&server).await.iter().filter(|r| r.method == "DELETE").count(), deletes);
    }
}

#[tokio::test]
async fn large_and_binary_results_are_not_dumped_on_an_agent() {
    let server = api(|r| match r.path.as_str() {
        "/png" => ResponseTemplate::new(200).set_body_raw(vec![1; 90_000], "image/png"),
        "/pdf" => ResponseTemplate::new(200).set_body_raw(vec![1; 10], "application/pdf"),
        "/fail" => ResponseTemplate::new(400),
        _ => ok(json!((0..3000).map(|n| json!({"id": n, "text": "x".repeat(40)})).collect::<Vec<_>>())),
    })
    .await;
    let world = Setup::default().build();
    let operations = json!(["png", "pdf", "fail", "big"].map(|n| json!({"name": n, "path": format!("/{n}")})));
    world.put(crm_source(&server, json!({ "operations": operations }))).await;
    let tools = world.tools();
    let call = |name: &'static str| tools.call(None, name, Object::new());
    let ToolAnswer::Image { metadata, mime_type, data_base64 } = call("ds_crm_png").await.unwrap() else {
        panic!("an image")
    };
    assert_eq!((mime_type.as_str(), data_base64.len(), &metadata["bytes"]), ("image/png", 120_000, &json!(90_000)));
    let ToolAnswer::Json(pdf) = call("ds_crm_pdf").await.unwrap() else { panic!("JSON") };
    assert!(pdf.get("data_base64").is_none() && pdf["note"].as_str().unwrap().starts_with("binary content"));
    let ToolAnswer::Json(big) = call("ds_crm_big").await.unwrap() else { panic!("JSON") };
    assert_eq!((&big["too_large"], &big["items"]), (&json!(true), &json!(3000)));
    assert!(big["message"].as_str().unwrap().starts_with("This operation returned 3000 records ("));
    let ToolAnswer::Json(failed) = call("ds_crm_fail").await.unwrap() else { panic!("JSON") };
    assert!(failed["error"].as_str().unwrap().contains("400"));
}

#[tokio::test]
async fn a_graphql_document_open_to_rewriting_is_no_tool() {
    let world = Setup::default().build();
    let operations = json!([
        {"name": "open", "query": "{ user(id: \"{params.id}\") { id } }", "params": [{"name": "id"}]},
        {"name": "safe", "query": "query($id: ID!) { user(id: $id) { id } }", "variables": {"id": "{params.id}"}, "params": [{"name": "id"}]},
    ]);
    let server = crm().await;
    world.put(crm_source(&server, json!({"kind": "graphql", "operations": operations}))).await;
    let names: Vec<String> = world.tools().list(None).await.unwrap().into_iter().map(|t| t.name).collect();
    assert_eq!(names, ["ds_crm_safe"]);
    assert!(world.tools().call(None, "ds_crm_open", object(json!({"id": "1"}))).await.is_err());
    assert!(seen(&server).await.is_empty());
}

fn call(workflow: &str, operation: &str, inline: bool) -> DataSourceCall {
    DataSourceCall {
        source: "crm".into(),
        operation: operation.into(),
        params: object(json!({"id": "1"})),
        limit: None,
        inline,
        run_id: "r1".into(),
        step_id: "s1".into(),
        workflow_id: workflow.into(),
    }
}

#[tokio::test]
async fn a_workflow_calls_what_its_scope_and_grants_allow() {
    let server = crm().await;
    let world = Setup::default().build();
    let grants = json!([grant(GranteeType::Workflow, "reader", GrantAccess::Read)]);
    world.put(crm_source(&server, json!({"visibility": "private", "owner_id": "ada", "grants": grants}))).await;
    world.workflow(json!({"id": "own", "visibility": "private", "owner_id": "ada"})).await;
    world.workflow(json!({"id": "reader", "visibility": "public"})).await;
    world.workflow(json!({"id": "other", "visibility": "public", "owner_id": "bo"})).await;
    // Nobody owns a workflow from a file: trusted like the deployment.
    world.workflow(json!({"id": "file", "visibility": "public"})).await;
    let sources = world.workflow_sources();
    for (workflow, operation, allowed) in [
        ("own", "list", true),
        ("own", "drop", true),
        ("reader", "list", true),
        ("reader", "drop", false),
        ("other", "list", false),
        ("file", "list", true),
        ("deleted", "list", false),
        ("", "list", false),
    ] {
        assert_eq!(sources.call(call(workflow, operation, true)).await.is_ok(), allowed, "{workflow} {operation}");
        assert_eq!(sources.preview(call(workflow, operation, true)).await.is_ok(), allowed, "{workflow} {operation}");
    }
    assert!(matches!(sources.call(call("own", "gone", true)).await, Err(Error::NotFound(_))));

    let reference = sources.call(call("own", "list", false)).await.unwrap();
    let lines: Vec<_> = futures::StreamExt::collect(sources.records(&reference).await.unwrap()).await;
    let lines: Vec<u8> = lines.into_iter().flat_map(|chunk| chunk.unwrap().to_vec()).collect();
    assert_eq!(String::from_utf8(lines).unwrap(), "{\"id\":1}\n{\"id\":2}\n");
    assert!(sources.records(&json!({"id": "x"})).await.is_err());
    assert!(sources.is_destructive("crm", "purge").await.unwrap());
    let plan = sources.preview(call("own", "purge", false)).await.unwrap();
    assert_eq!((&plan["affected_rows"], &plan["change_kind"]), (&json!(2), &json!("delete")));
    assert_eq!(sources.describe("crm", "drop", "own").await.unwrap().method, "DELETE");
}
