use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use wiremock::ResponseTemplate;

use carrier_core::model::DataShape;
use carrier_core::ports::{UsageLog, UsageRecord};
use carrier_core::{json, Error, Value};

use super::Output;
use crate::model::DataSourceDefinition;
use crate::testing::{api, bench, object, ok, seen, source, Bench, Seen};

type Source = Arc<DataSourceDefinition>;

async fn value(bench: &Bench, source: &Source, op: &str, params: Value) -> Result<Value, Error> {
    bench.executor.execute_value(source, op, object(params), None, None).await
}

async fn refused(bench: &Bench, source: &Source, op: &str, params: Value) -> String {
    value(bench, source, op, params).await.unwrap_err().to_string()
}

fn number(request: &Seen, name: &str) -> usize {
    request.q(name).parse().unwrap_or_default()
}

/// Items `from..to` of a collection of `total`.
fn items(from: usize, size: usize, total: usize) -> Vec<Value> {
    (from..(from + size).min(total)).map(|id| json!({"id": id})).collect()
}

#[tokio::test]
async fn a_value_of_one_operation_reaches_the_next_and_shared_ones_run_once() {
    let server = api(|r| match r.path.as_str() {
        "/users/7" => ok(json!({"id": 7, "org": {"id": 3}})),
        "/orgs/3" => ok(json!({"name": "o"})),
        "/users/7/badges" => ok(json!({"count": 2})),
        path => ok(json!({"path": path, "badges": r.q("badges")})),
    })
    .await;
    let source = source(
        &server.uri(),
        json!({"operations": [
            {"name": "user", "path": "/users/{params.id}", "params": [{"name": "id"}]},
            {"name": "org", "path": "/orgs/{user.org.id}"},
            {"name": "badges", "path": "/users/{user.id}/badges"},
            {"name": "report", "path": "/reports/{org.name}", "query_params": {"badges": "{badges.count}"}},
        ]}),
    );
    let report = value(&bench(), &source, "report", json!({"id": "7"})).await.unwrap();
    assert_eq!(report, json!({"path": "/reports/o", "badges": "2"}));
    let paths: Vec<String> = seen(&server).await.into_iter().map(|r| r.path).collect();
    assert_eq!(paths.iter().filter(|p| *p == "/users/7").count(), 1);
    assert_eq!(paths.len(), 4);
}

#[tokio::test]
async fn an_upstream_list_runs_the_operation_once_per_record_in_order() {
    let server = api(|r| match r.path.as_str() {
        "/users" => ok(json!(items(0, 12, 12))),
        path => ok(json!({"path": path})),
    })
    .await;
    let source = source(
        &server.uri(),
        json!({"operations": [
            {"name": "users", "path": "/users"}, {"name": "orders", "path": "/users/{users.id}/orders"},
            {"name": "pairs", "path": "/{users.id}/{orders.id}"},
        ]}),
    );
    let bench = bench();
    let result = value(&bench, &source, "orders", json!({})).await.unwrap();
    let expected: Vec<Value> =
        (0..12).map(|id| json!({"id": id, "result": {"path": format!("/users/{id}/orders")}})).collect();
    assert_eq!(result, json!(expected));
    let limited = bench.executor.execute_value(&source, "orders", object(json!({})), Some(2), None).await.unwrap();
    assert_eq!(limited.as_array().unwrap().len(), 2);
    assert!(refused(&bench, &source, "pairs", json!({})).await.contains("more than one array upstream"));
}

#[tokio::test]
async fn a_call_that_cannot_work_makes_no_request() {
    let server = api(|_| ok(json!({}))).await;
    let source = source(
        &server.uri(),
        json!({"operations": [
            {"name": "a", "path": "/{params.x}", "params": [{"name": "x"}, {"name": "n", "type": "number", "required": false}]},
            {"name": "b", "path": "/b/{a.id}"},
        ]}),
    );
    let bench = bench();
    for (op, params, expected) in [
        ("gone", json!({}), "gone"),
        ("a", json!({}), "x"),
        ("b", json!({}), "x"),
        ("a", json!({"x": "1", "n": "many"}), "number"),
        ("a", json!({"x": "../admin"}), "Operation 'a'"),
        ("a", json!({"x": ".."}), "Operation 'a'"),
    ] {
        let error = refused(&bench, &source, op, params.clone()).await;
        assert!(error.contains(expected), "{op} {params}: {error}");
    }
    assert!(seen(&server).await.is_empty());
}

#[tokio::test]
async fn path_values_cannot_change_the_address() {
    let server = api(|r| ok(json!(r.path))).await;
    let source = source(
        &server.uri(),
        json!({"operations": [
            {"name": "get", "path": "/v1/items/{params.id}/x", "params": [{"name": "id"}]},
        ]}),
    );
    for (id, path) in [
        ("a/b", "/v1/items/a%2Fb/x"),
        ("a?b#c", "/v1/items/a%3Fb%23c/x"),
        ("%2e%2e", "/v1/items/%252e%252e/x"),
        ("A-1_~", "/v1/items/A-1_~/x"),
    ] {
        assert_eq!(value(&bench(), &source, "get", json!({"id": id})).await.unwrap(), json!(path));
    }
}

#[tokio::test]
async fn parameters_travel_where_the_verb_carries_them() {
    let server = api(|r| ok(json!({"query": r.query, "body": r.body}))).await;
    let params = json!([
        {"name": "q"}, {"name": "size", "type": "number", "required": false, "default": 20},
        {"name": "dry", "type": "boolean", "required": false}, {"name": "tag", "required": false},
    ]);
    let source = source(
        &server.uri(),
        json!({"operations": [
            {"name": "read", "path": "/", "params": params, "query_params": {"label": "{params.tag}"}},
            {"name": "write", "method": "POST", "path": "/", "params": params, "query_params": {"dry_run": "{params.dry}"}},
        ]}),
    );
    let bench = bench();
    for (op, given, query, body) in [
        ("read", json!({"q": "a b"}), json!({"q": "a b", "size": "20"}), json!(null)),
        ("read", json!({"q": "x", "size": "5", "tag": "t"}), json!({"q": "x", "size": "5", "label": "t"}), json!(null)),
        ("write", json!({"q": "x", "dry": "true"}), json!({"dry_run": "true"}), json!({"q": "x", "size": 20})),
    ] {
        assert_eq!(value(&bench, &source, op, given).await.unwrap(), json!({"query": query, "body": body}), "{op}");
    }
}

#[tokio::test]
async fn every_way_to_page_collects_every_record() {
    const TOTAL: usize = 5;
    let server = api(|r| {
        let argument = |name: &str| r.body.pointer(name).and_then(Value::as_u64).unwrap_or_default() as usize;
        match r.path.as_str() {
            "/offset" => ok(json!({"items": items(number(r, "skip"), number(r, "size"), TOTAL)})),
            "/page" => ok(json!(items((number(r, "page") - 1) * 2, 2, TOTAL))),
            "/django" if number(r, "page") > 3 => ResponseTemplate::new(404),
            "/django" => ok(json!(items((number(r, "page") - 1) * 2, 2, TOTAL))),
            "/cursor" => {
                let (at, next) = (number(r, "after"), number(r, "after") + 2);
                ok(json!({"items": items(at, 2, TOTAL), "next": if next < TOTAL { json!(next.to_string()) } else { json!(null) }}))
            }
            "/body" => ok(json!({"items": items(argument("/pagination/skip"), argument("/pagination/limit"), TOTAL)})),
            "/graphql" => ok(json!({"data": {"rows": items(argument("/variables/page/offset"), 2, TOTAL)}})),
            _ => ResponseTemplate::new(500),
        }
    })
    .await;
    let read = |path: &str, paginate: Value| json!({"name": path, "path": format!("/{path}"), "paginate": paginate});
    let bench = bench();
    let http = json!({"operations": [
        read("offset", json!({"type": "offset", "param": "skip", "size_param": "size", "page_size": 2, "items_path": "items"})),
        read("page", json!({"type": "page", "param": "page"})),
        read("django", json!({"type": "page", "param": "page"})),
        read("cursor", json!({"type": "cursor", "param": "after", "cursor_path": "next", "items_path": "items"})),
        {"name": "body", "method": "POST", "path": "/body", "params": [{"name": "status"}], "paginate": {
            "type": "offset", "param": "pagination.skip", "size_param": "pagination.limit", "page_size": 2, "items_path": "items"}},
    ]});
    let http = source(&server.uri(), http);
    let graphql = source(
        &format!("{}/graphql", server.uri()),
        json!({"kind": "graphql", "operations": [
            {"name": "rows", "query": "query($page: P) { rows }", "variables": {"kind": "x"}, "mapping": "data.rows",
             "paginate": {"type": "offset", "param": "page.offset"}},
        ]}),
    );
    for (source, op) in
        [(&http, "offset"), (&http, "page"), (&http, "django"), (&http, "cursor"), (&http, "body"), (&graphql, "rows")]
    {
        let params = if op == "body" { json!({"status": "open"}) } else { json!({}) };
        assert_eq!(value(&bench, source, op, params.clone()).await.unwrap(), json!(items(0, 9, TOTAL)), "{op}");
        // A limit is what the caller asked for, not a truncation.
        let Output::Stream(few) = bench.executor.execute(source, op, object(params), Some(3)).await.unwrap() else {
            panic!("a stream")
        };
        assert_eq!((few.items, few.truncated), (3, false), "{op}");
    }
    let requests = seen(&server).await;
    assert!(requests.iter().filter(|r| r.path == "/body").all(|r| r.query.is_empty() && r.body["status"] == "open"));
    assert!(requests.iter().filter(|r| r.path == "/graphql").all(|r| r.body["variables"]["kind"] == "x"));
    let last_limited = requests.iter().rfind(|r| r.path == "/offset").unwrap();
    assert_eq!((last_limited.q("skip"), last_limited.q("size")), ("2", "1"), "a small limit asks for a small page");
}

#[tokio::test]
async fn graphql_errors_without_data_fail_the_call() {
    let server = api(|r| {
        let denied = json!([{"message": "not allowed", "path": ["rows"]}, {"message": "second"}]);
        ok(match r.body["variables"]["case"].as_str().unwrap() {
            "no data" => json!({"errors": denied}),
            "null data" => json!({"data": null, "errors": denied}),
            "null fields" => json!({"data": {"rows": null}, "errors": denied}),
            "partial" => json!({"data": {"rows": [{"id": 1}], "more": null}, "errors": denied}),
            "nothing found" => json!({"data": {"rows": null}}),
            _ => json!({"data": {"rows": []}, "errors": []}),
        })
    })
    .await;
    let operation = |name: &str, cut: Value| {
        let mut op = json!({"name": name, "query": "query { rows }", "variables": {"case": "{params.case}"},
                            "params": [{"name": "case"}]});
        op.as_object_mut().unwrap().extend(object(cut));
        op
    };
    let source = source(
        &server.uri(),
        json!({"kind": "graphql", "retries": {"attempts": 3, "backoff": 0.0}, "operations": [
            operation("mapped", json!({"mapping": "data.rows"})),
            operation("paged", json!({"paginate": {"type": "offset", "param": "at", "items_path": "data.rows"}})),
            operation("whole", json!({})),
            operation("both", json!({"mapping": "{rows: data.rows, errors: errors[].message}"})),
        ]}),
    );
    let bench = bench();
    let case = |name: &str| json!({"case": name});
    for op in ["mapped", "paged"] {
        for failure in ["no data", "null data", "null fields"] {
            let error = refused(&bench, &source, op, case(failure)).await;
            assert!(error.contains(&format!("operation '{op}': GraphQL error: not allowed; second")), "{error}");
        }
    }
    assert_eq!(seen(&server).await.len(), 6, "an answer is not asked for again");

    // Data next to errors, and results that show the errors, stay as they are.
    let partial = value(&bench, &source, "mapped", case("partial")).await.unwrap();
    assert_eq!(partial, json!([{"id": 1}]));
    let whole = value(&bench, &source, "whole", case("null data")).await.unwrap();
    assert_eq!(whole["errors"][0]["message"], "not allowed");
    let both = value(&bench, &source, "both", case("null fields")).await.unwrap();
    assert_eq!(both, json!({"rows": null, "errors": ["not allowed", "second"]}));
    // No errors, no failure.
    assert_eq!(value(&bench, &source, "mapped", case("nothing found")).await.unwrap(), json!(null));
    assert_eq!(value(&bench, &source, "mapped", case("empty")).await.unwrap(), json!([]));
}

#[tokio::test]
async fn an_incomplete_result_says_so() {
    let server = api(|r| ok(json!(items((number(r, "page").max(1) - 1) * 2, 2, 100)))).await;
    let paged = json!({"type": "page", "param": "page", "max_pages": 3});
    let source_with = |max: i64| {
        source(
            &server.uri(),
            json!({"max_result_bytes": max, "operations": [{"name": "list", "path": "/", "paginate": paged}]}),
        )
    };
    let bench = bench();
    let run = |source: Source| {
        let executor = bench.executor.clone();
        async move {
            let Output::Stream(reference) = executor.execute(&source, "list", object(json!({})), None).await.unwrap()
            else {
                panic!("a stream")
            };
            reference
        }
    };
    let cut_by_pages = run(source_with(0)).await;
    assert_eq!((cut_by_pages.items, cut_by_pages.truncated), (6, true));
    let cut_by_size = run(source_with(20)).await;
    assert_eq!((cut_by_size.items, cut_by_size.truncated), (2, true));
}

#[tokio::test]
async fn a_result_is_a_reference_whatever_its_size() {
    let server = api(|r| if r.path == "/one" { ok(json!({"id": 1})) } else { ok(json!([{"id": 1}])) }).await;
    let source = source(
        &server.uri(),
        json!({"operations": [{"name": "one", "path": "/one"}, {"name": "list", "path": "/list"}]}),
    );
    let bench = bench();
    for (op, shape, whole) in
        [("one", DataShape::Value, json!({"id": 1})), ("list", DataShape::List, json!([{"id": 1}]))]
    {
        let Output::Stream(reference) = bench.executor.execute(&source, op, object(json!({})), None).await.unwrap()
        else {
            panic!("a stream")
        };
        assert_eq!((reference.shape, reference.items, reference.operation.as_str()), (shape, 1, op));
        assert_eq!(bench.executor.load(&reference, None).await.unwrap(), whole);
        let refused = bench.executor.load(&reference, Some(3)).await.unwrap_err();
        assert!(refused.to_string().contains("over the 3-byte limit"));
    }
}

#[tokio::test]
async fn a_document_over_the_ceiling_is_refused_not_cut() {
    let server = api(|_| ok(json!({"text": "x".repeat(100)}))).await;
    let source = source(&server.uri(), json!({"max_result_bytes": 50, "operations": [{"name": "one", "path": "/"}]}));
    let bench = bench();
    assert!(refused(&bench, &source, "one", json!({})).await.contains("cannot be truncated"));
    assert_eq!(bench.streams.len(), 0);
}

#[tokio::test]
async fn the_cache_lives_as_long_as_its_time_and_its_stream() {
    let server = api(|r| ok(json!([{"q": r.q("q")}]))).await;
    let source = source(
        &server.uri(),
        json!({
            "cache": {"ttl_seconds": 60}, "operations": [{"name": "list", "path": "/", "params": [{"name": "q"}]}],
        }),
    );
    let bench = bench();
    let count = || async { seen(&server).await.len() };
    let get = |q: &'static str| value(&bench, &source, "list", json!({ "q": q }));
    get("a").await.unwrap();
    get("a").await.unwrap();
    assert_eq!(count().await, 1);
    assert_eq!(get("b").await.unwrap(), json!([{"q": "b"}]));
    assert_eq!(count().await, 2);
    for q in [json!({"x": 1, "y": 2}), json!({"y": 2, "x": 1})] {
        value(&bench, &source, "list", json!({ "q": q })).await.unwrap();
        assert_eq!(count().await, 3, "the order of fields makes no other call");
    }
    bench.streams.sweep();
    assert_eq!(get("a").await.unwrap(), json!([{"q": "a"}]));
    assert_eq!(count().await, 4);
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(61)).await;
    tokio::time::resume();
    get("a").await.unwrap();
    assert_eq!(count().await, 5);
}

#[tokio::test]
async fn only_failures_that_may_pass_are_retried() {
    for (status, attempts, op_attempts, expected) in
        [(503, 3, None, 3), (429, 2, None, 2), (400, 3, None, 1), (404, 3, None, 1), (503, 3, Some(1), 1)]
    {
        let server = api(move |_| ResponseTemplate::new(status)).await;
        let retries = op_attempts.map(|n| json!({"attempts": n, "backoff": 0}));
        let source = source(
            &server.uri(),
            json!({
                "retries": {"attempts": attempts, "backoff": 0}, "operations": [{"name": "get", "path": "/", "retries": retries}],
            }),
        );
        let error = refused(&bench(), &source, "get", json!({})).await;
        assert!(error.contains(&status.to_string()), "{error}");
        assert_eq!(seen(&server).await.len(), expected, "{status}");
    }
    let calls = AtomicUsize::new(0);
    let server = api(move |_| {
        if calls.fetch_add(1, Ordering::SeqCst) == 0 {
            ResponseTemplate::new(502)
        } else {
            ok(json!({"ok": true}))
        }
    })
    .await;
    let source = source(
        &server.uri(),
        json!({"retries": {"attempts": 2, "backoff": 0}, "operations": [{"name": "get", "path": "/"}]}),
    );
    assert_eq!(value(&bench(), &source, "get", json!({})).await.unwrap(), json!({"ok": true}));
}

#[tokio::test]
async fn a_failed_page_leaves_no_stream_behind() {
    let server = api(|r| if number(r, "page") == 1 { ok(json!([1])) } else { ResponseTemplate::new(500) }).await;
    let source = source(
        &server.uri(),
        json!({"operations": [{"name": "list", "path": "/", "paginate": {"type": "page", "param": "page"}}]}),
    );
    let bench = bench();
    assert!(refused(&bench, &source, "list", json!({})).await.contains("500"));
    assert_eq!(bench.streams.len(), 0);
}

#[tokio::test]
async fn a_key_in_the_query_string_is_sent_and_never_shown() {
    let secret = "sk-unit-test-query-key";
    let server = api(move |r| match r.path.as_str() {
        "/echo" => ok(json!({"url": format!("https://x.example/?key={}", r.q("key"))})),
        _ => ResponseTemplate::new(403),
    })
    .await;
    let source = source(
        &server.uri(),
        json!({
            "auth": {"type": "query", "param_name": "key", "value": secret},
            "operations": [{"name": "echo", "path": "/echo", "params": [{"name": "key", "required": false}]}, {"name": "fail", "path": "/fail"}],
        }),
    );
    let bench = bench();
    // A parameter of the same name does not replace the credential.
    let echoed = value(&bench, &source, "echo", json!({"key": "mine"})).await.unwrap().to_string();
    let failed = refused(&bench, &source, "fail", json!({})).await;
    assert!(!echoed.contains(secret) && !failed.contains(secret), "{echoed} {failed}");
    assert!(seen(&server).await.iter().all(|r| r.q("key") == secret));
}

#[tokio::test]
async fn a_stored_secret_does_not_follow_a_changed_address() {
    let server = api(|_| ok(json!({}))).await;
    let source = source(
        &server.uri(),
        json!({
            "auth": {"type": "bearer", "token": "sk-unit-test-moved", "bound_host": "api.example"}, "operations": [{"name": "get", "path": "/"}],
        }),
    );
    assert!(refused(&bench(), &source, "get", json!({})).await.contains("was entered for api.example"));
    assert!(seen(&server).await.is_empty());
}

#[tokio::test]
async fn binary_responses_become_one_record() {
    let server = api(|r| match r.path.as_str() {
        "/png" => ResponseTemplate::new(200).set_body_raw(vec![0x89, b'P'], "image/png"),
        "/text" => ResponseTemplate::new(200).set_body_raw("{\"a\": 1}", "text/plain"),
        "/empty" => ResponseTemplate::new(204),
        _ => ResponseTemplate::new(200).set_body_raw("<html>", "text/html"),
    })
    .await;
    let op = |name: &str| json!({"name": name, "path": format!("/{name}")});
    let source = source(&server.uri(), json!({"operations": [op("png"), op("text"), op("empty"), op("html")]}));
    let bench = bench();
    let picture = value(&bench, &source, "png", json!({})).await.unwrap();
    assert_eq!(
        (&picture["content_type"], &picture["bytes"], &picture["data_base64"]),
        (&json!("image/png"), &json!(2), &json!("iVA="))
    );
    assert_eq!(value(&bench, &source, "text", json!({})).await.unwrap(), json!({"a": 1}));
    assert_eq!(value(&bench, &source, "empty", json!({})).await.unwrap(), json!(null));
    assert!(refused(&bench, &source, "html", json!({})).await.contains("is not JSON"));
}

#[tokio::test]
async fn answers_are_checked_and_mapped() {
    let server = api(|_| ok(json!({"items": [{"id": 1, "x": 2}], "total": "1"}))).await;
    let op = |name: &str, extra: Value| {
        let mut op = object(json!({"name": name, "path": "/"}));
        op.extend(object(extra));
        op
    };
    let schema = |fields: Value| json!({"response_schema": fields});
    let source = source(
        &server.uri(),
        json!({"operations": [
            op("mapped", json!({"mapping": "items[].{key: id}"})),
            op("valid", schema(json!({"type": "object", "required": ["items"]}))),
            op("missing", schema(json!({"type": "object", "required": ["rows"]}))),
            op("typed", schema(json!({"properties": {"total": {"type": "integer"}}}))),
        ]}),
    );
    let bench = bench();
    assert_eq!(value(&bench, &source, "mapped", json!({})).await.unwrap(), json!([{"key": 1}]));
    assert!(value(&bench, &source, "valid", json!({})).await.is_ok());
    assert!(refused(&bench, &source, "missing", json!({})).await.contains("rows"));
    assert!(refused(&bench, &source, "typed", json!({})).await.contains("total"));
}

#[tokio::test]
async fn a_preview_resolves_the_targets_without_the_call() {
    let server = api(|_| ok(json!(items(0, 25, 25)))).await;
    let source = source(
        &server.uri(),
        json!({"operations": [
            {"name": "old", "path": "/rows"},
            {"name": "purge", "method": "DELETE", "path": "/rows/{old.id}"},
            {"name": "drop", "method": "DELETE", "path": "/rows/{params.id}", "params": [{"name": "id"}, {"name": "ids", "type": "array", "required": false}]},
        ]}),
    );
    let bench = bench();
    let plan = bench.executor.preview(&source, "purge", object(json!({}))).await.unwrap();
    assert_eq!((plan.affected_rows, plan.targets.len(), plan.sample.len()), (25, 20, 20));
    assert_eq!(plan.targets[1], format!("DELETE {}/rows/1", server.uri()));
    let one = bench.executor.preview(&source, "drop", object(json!({"id": "9"}))).await.unwrap();
    assert_eq!((one.affected_rows, one.targets), (1, vec![format!("DELETE {}/rows/9", server.uri())]));
    let many = bench.executor.preview(&source, "drop", object(json!({"id": "9", "ids": [1, 2, 3]}))).await.unwrap();
    assert_eq!((many.affected_rows, many.rows_label.as_str()), (3, "3 from `ids`"));
    assert!(seen(&server).await.iter().all(|r| r.method == "GET"));
}

#[derive(Default)]
struct Recorded(std::sync::Mutex<Vec<UsageRecord>>);

#[async_trait::async_trait]
impl UsageLog for Recorded {
    async fn record(&self, usage: UsageRecord) {
        self.0.lock().unwrap().push(usage);
    }
}

#[tokio::test]
async fn the_traffic_of_an_operation_is_reported_once_however_it_ends() {
    let server = api(|r| match r.path.as_str() {
        "/list" => ok(json!([{"id": 1}, {"id": 2}])),
        "/broken" => ResponseTemplate::new(500),
        _ => ok(json!({"ok": true})),
    })
    .await;
    let source = source(
        &server.uri(),
        json!({"cache": {"ttl_seconds": 60}, "operations": [
            {"name": "list", "path": "/list"},
            {"name": "save", "path": "/save/{list.id}", "method": "POST",
                "params": [{"name": "n", "required": false, "default": "12345"}]},
            {"name": "broken", "path": "/broken"},
        ]}),
    );
    let log = Arc::new(Recorded::default());
    let executor = bench().executor.counted_by(log.clone()).for_workflow("wf");
    for operation in ["save", "list", "broken"] {
        let _ = executor.execute(&source, operation, object(json!({})), None).await;
    }
    let records = std::mem::take(&mut *log.0.lock().unwrap());
    let (list, one, sent) = (r#"[{"id":1},{"id":2}]"#.len(), r#"{"ok":true}"#.len(), r#"{"n":"12345"}"#.len());
    let seen: Vec<_> = records
        .iter()
        .map(|r| (r.key.outcome.as_deref().unwrap(), r.count.bytes_in as usize, r.count.bytes_out as usize))
        .collect();
    // The second one came from the cache.
    assert_eq!(seen, [("succeeded", list + 2 * one, 2 * sent), ("failed", 0, 0)]);
    let key = &records[0].key;
    assert_eq!((key.source_id.as_deref(), key.workflow_id.as_deref()), (Some("crm"), Some("wf")));
}
