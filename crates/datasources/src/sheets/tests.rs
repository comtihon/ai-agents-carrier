use std::sync::Arc;

use wiremock::MockServer;

use carrier_core::{json, Error, Value};

use super::*;
use crate::model::{DataSourceDefinition, SheetBinding};
use crate::testing::{bench, binding_json, object, projects, seen, source, spreadsheet, Seen};

fn stored(server: &MockServer, binding: Value) -> Arc<DataSourceDefinition> {
    let mut binding: SheetBinding = serde_json::from_value(binding_json(binding)).unwrap();
    binding.schema.fingerprint = header_fingerprint(&binding.schema.headers);
    let mut source =
        DataSourceDefinition::clone(&source(&server.uri(), json!({"operations": google_sheets_operations()})));
    set_bindings(&mut source, vec![binding]);
    Arc::new(source)
}

async fn run(source: &Arc<DataSourceDefinition>, params: Value) -> Result<Value, Error> {
    bench().executor.execute_value(source, "b", object(params), None, None).await
}

async fn writes(server: &MockServer) -> Vec<Seen> {
    seen(server).await.into_iter().filter(|r| r.method != "GET").collect()
}

#[tokio::test]
async fn reads_find_rows_by_header() {
    let server = spreadsheet(projects()).await;
    let by_key = json!({"mode": "row_by_key", "columns": ["id", "status"], "key_column": "id", "key_value": {"from": "state.id"}});
    let open = json!({"columns": ["id", "owner"], "filter": {"clauses": [{"column": "status", "op": "eq", "value": {"literal": "open"}}]}});
    for (read, params, expected) in [
        (
            json!({"columns": ["id", "owner"], "limit": 2}),
            json!({}),
            json!([{"id": 1, "owner": "ada"}, {"id": 2, "owner": ""}]),
        ),
        (open, json!({}), json!([{"id": 1, "owner": "ada"}, {"id": "3", "owner": "bo"}])),
        (by_key.clone(), json!({"id": "2"}), json!({"id": 2, "status": "closed"})),
        (by_key, json!({"id": 9}), json!(null)),
    ] {
        let source = stored(&server, json!({"operation": "read", "read": read.clone()}));
        assert_eq!(run(&source, params).await.unwrap(), expected, "{read}");
    }
}

fn update(extra: Value) -> Value {
    let mut write = json!({
        "mode": "update_by_key", "key_column": "id", "key_value": {"from": "state.id"},
        "columns": {"status": {"from": "state.status"}},
    });
    write.as_object_mut().unwrap().extend(object(extra));
    json!({"operation": "write", "write": write})
}

#[tokio::test]
async fn an_update_writes_only_the_named_cell_of_the_row_found() {
    let server = spreadsheet(projects()).await;
    let source = stored(&server, update(json!({})));
    let params = json!({"id": "2", "status": "open"});
    let shown = bench().executor.preview(&source, "b", object(params.clone())).await.unwrap();
    assert_eq!((shown.affected_rows, shown.rows_label.as_str()), (1, "row 3"));
    assert_eq!(shown.targets, ["Plan · Projects row 3"]);
    assert_eq!(shown.sample.len(), 1);
    assert!(writes(&server).await.is_empty(), "a preview writes nothing");

    let result = run(&source, params).await.unwrap();
    assert_eq!(
        (&result["status"], &result["row_number"], &result["cells_written"]),
        (&json!("ok"), &json!(3), &json!(1))
    );
    assert_eq!(result["cells"][0]["before"], json!("closed"));
    let written = writes(&server).await;
    assert_eq!(written.len(), 1);
    assert_eq!(written[0].path, "/v4/spreadsheets/f1/values:batchUpdate");
    assert_eq!(written[0].body["data"], json!([{"range": "Projects!B3", "values": [["open"]]}]));
}

#[tokio::test]
async fn a_missing_row_does_what_the_binding_says() {
    let server = spreadsheet(projects()).await;
    let params = json!({"id": "9", "status": "new"});
    let failed = run(&stored(&server, update(json!({"on_missing": "error"}))), params.clone()).await.unwrap_err();
    assert!(failed.to_string().contains("on_missing is 'error'"));
    let skipped = run(&stored(&server, update(json!({"on_missing": "skip"}))), params.clone()).await.unwrap();
    assert_eq!(skipped["status"], "skipped");
    assert!(writes(&server).await.is_empty());
    run(&stored(&server, update(json!({"on_missing": "append"}))), params).await.unwrap();
    let written = writes(&server).await;
    assert!(written[0].path.ends_with(":append"));
    assert_eq!(written[0].q("insertDataOption"), "INSERT_ROWS");
    assert_eq!(written[0].body["values"], json!([["", "new"]]));
}

#[tokio::test]
async fn nothing_is_read_or_written_once_the_header_row_changed() {
    let server = spreadsheet(json!([["id", "owner", "status"], [2, "ada", "open"]])).await;
    for binding in [update(json!({})), json!({"operation": "read", "read": {"columns": ["id"]}})] {
        let error = run(&stored(&server, binding), json!({"id": 2, "status": "x"})).await.unwrap_err().to_string();
        assert!(error.contains("header"), "{error}");
    }
    assert!(writes(&server).await.is_empty());
}

#[tokio::test]
async fn a_probe_shows_tabs_headers_and_samples() {
    let server = spreadsheet(projects()).await;
    let source = source(&server.uri(), json!({"operations": google_sheets_operations()}));
    let executor = bench().executor;
    let found = probe(&executor, &source, "f1", None, 1).await.unwrap();
    assert_eq!((found.sheet.as_str(), found.sheet_id, found.range.as_str()), ("Projects", Some(7), "Projects!A1:Z6"));
    assert_eq!(found.headers, ["id", "status", "owner"]);
    assert_eq!(found.sample_rows[1], [json!(2), json!("closed"), json!("")]);
    assert_eq!(found.fingerprint, header_fingerprint(&found.headers));
    let gone = probe(&executor, &source, "f1", Some("Gone"), 1).await.unwrap_err().to_string();
    assert!(gone.contains("Tabs: Projects"), "{gone}");
}
