use wiremock::MockServer;

use carrier_core::{json, Error, Value};

use crate::executor::Executor;
use crate::testing::{api, bench, object, ok, seen, source, Seen};

/// BigQuery with a table of `total` rows, answering a dry run with
/// `statement` and `bytes`.
async fn warehouse(statement: &'static str, bytes: &'static str, total: usize) -> MockServer {
    api(move |r: &Seen| {
        if r.method == "GET" {
            let start: usize = r.q("pageToken").parse().unwrap_or_default();
            let end = (start + r.q("maxResults").parse::<usize>().unwrap().min(2)).min(total);
            let rows: Vec<Value> = (start..end).map(|n| json!({"f": [{"v": n.to_string()}, {"v": "1.5"}]})).collect();
            let fields = json!([{"name": "n", "type": "INTEGER"}, {"name": "amount", "type": "NUMERIC"}]);
            let token = (end < total).then(|| end.to_string());
            return ok(json!({"jobComplete": true, "schema": {"fields": fields}, "rows": rows, "pageToken": token}));
        }
        if r.body["configuration"]["dryRun"] == true {
            return ok(json!({"statistics": {"totalBytesProcessed": bytes, "query": {"statementType": statement}}}));
        }
        ok(json!({"jobReference": {"jobId": "job-1", "location": "EU"}}))
    })
    .await
}

async fn run(
    server: &MockServer,
    settings: Value,
    op: Value,
    params: Value,
    limit: Option<u64>,
) -> Result<Value, Error> {
    let mut op = op;
    op["name"] = json!("spend");
    let source = source("", json!({"kind": "bigquery", "bigquery": settings, "operations": [op]}));
    let executor: Executor = bench().executor.with_bigquery_endpoint(&server.uri());
    executor.execute_value(&source, "spend", object(params), limit, None).await
}

fn select() -> Value {
    json!({"sql": "SELECT n, amount FROM t WHERE month = @month", "params": [{"name": "month"}]})
}

#[tokio::test]
async fn a_select_is_planned_then_run_with_bound_parameters() {
    let server = warehouse("SELECT", "1024", 3).await;
    let month = "2026-01'; DROP TABLE t; --";
    let rows = run(&server, json!({"project_id": "billing"}), select(), json!({"month": month}), None).await.unwrap();
    assert_eq!(rows.as_array().unwrap().len(), 3);
    assert_eq!(rows[2]["n"], json!(2));
    let requests = seen(&server).await;
    assert_eq!(requests[0].path, "/projects/billing/jobs");
    assert_eq!(requests[0].headers["authorization"], "Bearer own:https://www.googleapis.com/auth/cloud-platform");
    let query = &requests[1].body["configuration"]["query"];
    assert_eq!(query["maximumBytesBilled"], json!((20u64 << 30).to_string()));
    assert_eq!(query["queryParameters"][0]["parameterValue"]["value"], json!(month));
    assert!(!query["query"].as_str().unwrap().contains("DROP"));
}

#[tokio::test]
async fn nothing_runs_that_bigquery_does_not_call_a_cheap_select() {
    for (statement, bytes, settings, sql, expected, requests) in [
        ("SELECT", "1", json!({}), "DELETE FROM t WHERE true", "spend", 0),
        ("SELECT", "1", json!({}), "", "has no sql", 0),
        ("SCRIPT", "1", json!({}), "SELECT 1", "is a SCRIPT statement, not a SELECT", 1),
        ("SELECT", "99999999999", json!({}), "SELECT 1", "over the source's cap of 20.0 GiB", 1),
        ("SELECT", "2000", json!({"maximum_bytes_billed": 1000}), "SELECT 1", "maximum_bytes_billed", 1),
    ] {
        let server = warehouse(statement, bytes, 1).await;
        let error = run(&server, settings, json!({ "sql": sql }), json!({}), None).await.unwrap_err().to_string();
        assert!(error.contains(expected), "{sql}: {error}");
        assert_eq!(seen(&server).await.len(), requests, "{sql}");
    }
}

#[tokio::test]
async fn too_many_rows_are_an_error_but_a_limit_is_not() {
    let server = warehouse("SELECT", "1", 5).await;
    let settings = json!({"max_rows": 3});
    let month = json!({"month": "x"});
    let error = run(&server, settings.clone(), select(), month.clone(), None).await.unwrap_err().to_string();
    assert!(error.contains("more than 3 rows"), "{error}");
    let rows = run(&server, settings, select(), month, Some(3)).await.unwrap();
    assert_eq!(rows.as_array().unwrap().len(), 3);
}
