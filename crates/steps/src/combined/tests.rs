use std::sync::Arc;

use carrier_core::ports::DataSourceCall;
use carrier_core::step::{BuildContext, StepType};
use carrier_core::{json, Error, Result, Value};
use carrier_store::MemoryStore;

use super::CombinedDatasource;
use crate::scripts::ScriptDefinition;
use crate::testing::{build, done, failed, python, step, workflow, FakeScripts, FakeSources, FakeStreams};
use crate::StreamLimits;

struct Fixture {
    kind: CombinedDatasource,
    sources: Arc<FakeSources>,
    streams: Arc<FakeStreams>,
    store: MemoryStore,
}

fn fixture(sources: FakeSources, script: FakeScripts) -> Fixture {
    let (sources, streams, store) = (Arc::new(sources), Arc::new(FakeStreams::default()), MemoryStore::new());
    let python = python(&store, Arc::clone(&streams), script);
    let kind = CombinedDatasource::new(
        Arc::clone(&sources) as _,
        Arc::clone(&streams) as _,
        python,
        StreamLimits { read_all_max_bytes: 200, ..StreamLimits::default() },
    );
    Fixture { kind, sources, streams, store }
}

/// `detail` of id 2 fails; everything else echoes its parameters.
fn answer(call: &DataSourceCall) -> Result<Value> {
    if call.operation == "detail" && call.params.get("id") == Some(&json!(2)) {
        return Err(Error::Upstream("HTTP 500".into()));
    }
    Ok(json!({ "echo": call.params }))
}

fn no_script() -> FakeScripts {
    FakeScripts::new(|_, _| Err(Error::Internal("no script expected".into())))
}

fn detail(extra: Value) -> Value {
    let mut part = json!({"id": "detail", "type": "data_source", "source": "crm", "operation": "detail"});
    part.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
    part
}

#[tokio::test]
async fn parts_see_earlier_outputs_and_a_list_param_loops() {
    let f = fixture(
        FakeSources::new(answer),
        FakeScripts::new(|request, _| Ok(json!({"ids": [1, 3], "from": request.globals["parts"]["first"]["echo"]}))),
    );
    let parts = json!([
        {"id": "first", "type": "data_source", "source": "crm", "operation": "list", "params": {"q": "{query}"}},
        {"id": "sel", "type": "python", "code": "output = parts['first']"},
        detail(json!({"params": {"id": "{sel[ids]}", "fixed": "x"}})),
    ]);
    let update = done(&f.kind, json!({"output_key": "rows", "parts": parts}), json!({"query": "open"})).await;
    let id = update["rows"]["id"].as_str().unwrap();
    assert_eq!(
        f.streams.records(id),
        [
            json!({"id": 1, "result": {"echo": {"fixed": "x", "id": 1}}}),
            json!({"id": 3, "result": {"echo": {"fixed": "x", "id": 3}}}),
        ]
    );
    assert_eq!(f.sources.params()[0], json!({"q": "open"}));
    let trace = &update["_combined_s"];
    assert_eq!(trace["output_part"], "detail");
    let statuses: Vec<_> = trace["parts"].as_array().unwrap().iter().map(|part| &part["status"]).collect();
    assert_eq!(statuses, ["finished", "finished", "finished"]);
    let last = &trace["parts"][2];
    assert_eq!((&last["calls"], &last["records"], &last["loop_param"]), (&json!(2), &json!(2), &json!("id")));
}

#[tokio::test]
async fn errors_of_single_calls_are_counted_and_fail_the_step_only_on_request() {
    let f = fixture(FakeSources::new(answer), no_script());
    let update = done(&f.kind, json!({"parts": [detail(json!({"params": {"id": [1, 2, 3]}}))]}), json!({})).await;
    let part = &update["_combined_s"]["parts"][0];
    assert_eq!((&part["error_count"], &part["calls"], &part["records"]), (&json!(1), &json!(3), &json!(2)));
    assert_eq!(part["errors"], json!(["id=2: HTTP 500"]));

    let kept = json!({"parts": [detail(json!({"params": {"id": [2]}, "include_errors": true}))]});
    let update = done(&f.kind, kept, json!({})).await;
    assert_eq!(f.streams.records(update["s"]["id"].as_str().unwrap()), [json!({"id": 2, "error": "HTTP 500"})]);

    let strict = json!({"output_key": "rows", "parts": [
        detail(json!({"params": {"id": [1, 2]}, "fail_on_error": true})),
        {"id": "after", "type": "python", "code": "output = 1"},
    ]});
    let (update, error) = failed(&f.kind, strict, json!({})).await;
    assert_eq!(error, "part 'detail': id=2: HTTP 500");
    assert_eq!(update["rows"], json!({"error": error, "part": "detail"}));
    assert_eq!(update["error"], format!("[step 's'] {error}"));
    assert_eq!(update["_combined_s"]["parts"][0]["status"], "failed");
    assert_eq!(update["_combined_s"]["parts"][1]["status"], "skipped");
}

#[tokio::test]
async fn an_array_param_is_one_call() {
    let mut sources = FakeSources::new(answer);
    sources.info.array_params = vec!["id".into()];
    let f = fixture(sources, no_script());
    let update = done(&f.kind, json!({"parts": [detail(json!({"params": {"id": [1, 2]}}))]}), json!({})).await;
    assert_eq!(update["s"], json!({"echo": {"id": [1, 2]}}));
}

#[tokio::test]
async fn for_each_merges_a_parameter_set_per_call() {
    let f = fixture(FakeSources::new(answer), no_script());
    let each = detail(json!({"params": {"a": 0, "b": 0}, "for_each": "{sets}"}));
    let update = done(&f.kind, json!({"parts": [each]}), json!({"sets": [{"a": 1}, {"b": 2}]})).await;
    let records = f.streams.records(update["s"]["id"].as_str().unwrap());
    assert_eq!(records[0], json!({"params": {"a": 1}, "result": {"echo": {"a": 1, "b": 0}}}));
    assert_eq!(records[1]["result"]["echo"], json!({"a": 0, "b": 2}));

    for (fields, message) in [
        (json!({"for_each": "{sets}", "params": {"id": [1]}}), "both drive a loop"),
        (json!({"for_each": "{none}"}), "expected a list of mappings"),
        (json!({"params": {"a": [1], "b": [2]}}), "only one param may drive a loop"),
    ] {
        let (_, error) = failed(&f.kind, json!({"parts": [detail(fields)]}), json!({"sets": [{"a": 1}]})).await;
        assert!(error.contains(message), "{error}");
    }
}

#[tokio::test]
async fn a_stream_drives_a_loop_and_feeds_a_script_within_the_memory_limit() {
    let f = fixture(
        FakeSources::new(answer),
        FakeScripts::new(|request, records| {
            Ok(json!({"streamed": records.len(), "loaded": request.globals["parts"]["loop"]}))
        }),
    );
    let small = f.streams.put(json!([5, 6])).await.to_state();
    let parts = json!([
        detail(json!({"id": "loop", "params": {"id": "{ids}"}})),
        {"id": "sum", "type": "python", "stream": "loop", "code": "output = parts['loop']"},
    ]);
    let update = done(&f.kind, json!({"parts": parts}), json!({"ids": small})).await;
    assert_eq!(update["s"]["streamed"], 2);
    // The part it streams is not loaded as well.
    assert_eq!(update["s"]["loaded"]["__stream__"], 1);

    let parts = json!([
        detail(json!({"id": "loop", "params": {"id": [10, 11, 12, 13, 14, 15]}})),
        {"id": "sum", "type": "python", "code": "output = parts['loop']"},
    ]);
    let (_, error) = failed(&f.kind, json!({"parts": parts}), json!({})).await;
    assert!(error.contains("STREAM_READ_ALL_MAX_BYTES") && error.contains("`stream: loop`"), "{error}");
}

#[tokio::test]
async fn nested_pipelines_and_library_scripts() {
    let f = fixture(FakeSources::new(answer), FakeScripts::new(|request, _| Ok(request.code.clone().into())));
    let script = ScriptDefinition { id: "lib".into(), code: "output = 9".into(), ..ScriptDefinition::default() };
    carrier_core::ports::Repository::insert(&f.store.repository::<ScriptDefinition>(), &script).await.unwrap();
    let fields = json!({"parts": [{
        "id": "outer", "type": "combined_datasource", "output": "a",
        "parts": [
            {"id": "a", "type": "python", "script_id": "lib", "code": "stale"},
            {"id": "b", "type": "python", "code": "output = 2"},
        ],
    }]});
    let update = done(&f.kind, fields, json!({})).await;
    assert_eq!(update["s"], "output = 9");
    let outer = &update["_combined_s"]["parts"][0];
    assert_eq!(outer["output_part"], "a");
    assert_eq!(outer["parts"][1]["path"], "outer.b");
}

#[tokio::test]
async fn a_script_that_returns_only_an_error_fails_its_part() {
    let f = fixture(FakeSources::new(answer), FakeScripts::new(|_, _| Ok(json!({"error": "bad input"}))));
    let (_, error) = failed(&f.kind, json!({"parts": [{"id": "p", "type": "python", "code": "x"}]}), json!({})).await;
    assert_eq!(error, "part 'p': script returned error: bad input");
}

#[tokio::test]
async fn destructive_operations_are_refused() {
    let f = fixture(FakeSources::destructive(1), no_script());
    let fields = json!({"parts": [detail(json!({}))]});
    let (_, error) = failed(&f.kind, fields.clone(), json!({})).await;
    assert!(error.contains("is destructive; use a data_source step"), "{error}");
    assert!(f.sources.params().is_empty());

    let workflow = workflow(json!({}));
    let ctx = BuildContext { workflow: &workflow };
    let problems = f.kind.check_references(&step(&f.kind, fields), &ctx).await.unwrap();
    assert!(problems[0].contains("only acquires data"), "{problems:?}");
    let fields = json!({"parts": [
        detail(json!({"source": "missing"})), {"id": "p", "type": "python", "script_id": "gone"},
    ]});
    let problems = f.kind.check_references(&step(&f.kind, fields), &ctx).await.unwrap();
    assert!(problems[0].ends_with("Data source 'missing' not found"), "{problems:?}");
    assert!(problems[1].ends_with("script 'gone' not found in the library"), "{problems:?}");
}

#[test]
fn structural_mistakes_are_reported() {
    let f = fixture(FakeSources::new(answer), no_script());
    let python = |id: &str, code: &str| json!({"id": id, "type": "python", "code": code});
    let cases = [
        (json!([]), "`parts` must be a non-empty list"),
        (json!([{"type": "python", "code": "x"}]), "missing `id`"),
        (json!([python("a", "x"), python("a", "x")]), "duplicate part id 'a'"),
        (json!([{"id": "a", "type": "llm"}]), "unknown part type 'llm'"),
        (json!([{"id": "a", "type": "data_source", "source": "x"}]), "missing `operation`"),
        (json!([{"id": "a", "type": "python"}]), "needs `script_id` or `code`"),
        (json!([python("a", "parts['b']"), python("b", "x")]), "forward reference"),
        (json!([python("a", "parts.get('zz')")]), "reads parts['zz'], which is no earlier part"),
        (json!([detail(json!({"params": {"id": "{detail[x]}"}}))]), "references itself"),
        (json!([detail(json!({"for_each": "{b}"})), python("b", "x")]), "for_each template references part 'b'"),
        (json!([{"id": "a", "type": "python", "code": "x", "stream": "b"}, python("b", "x")]), "names a later part"),
        (json!([{"id": "a", "type": "combined_datasource", "parts": []}]), "part 'a': `parts` must be"),
    ];
    for (parts, message) in cases {
        let error = build(&f.kind, json!({ "parts": parts })).err().unwrap().to_string();
        assert!(error.contains(message), "{message}: {error}");
    }
    let error = build(&f.kind, json!({"output": "z", "parts": [python("a", "x")]})).err().unwrap().to_string();
    assert!(error.contains("`output: z` names no part"), "{error}");
}

#[test]
fn an_unsandboxed_part_needs_an_administrator() {
    let f = fixture(FakeSources::new(answer), no_script());
    let nested = |sandbox: bool| {
        json!({"parts": [{"id": "o", "type": "combined_datasource", "parts": [
            {"id": "p", "type": "python", "code": "x", "sandbox": sandbox},
        ]}]})
    };
    assert_eq!(f.kind.admin_only(&step(&f.kind, nested(true))), None);
    assert!(f.kind.admin_only(&step(&f.kind, nested(false))).unwrap().starts_with("part 'o.p':"));
}
